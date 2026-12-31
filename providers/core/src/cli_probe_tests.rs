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
    // Checked at once: the cancelled question itself waited for the cleanup.
    assert!(!PathBuf::from(dir.text("home")).exists());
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
    assert!(!PathBuf::from(dir.text("home")).exists());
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

/// Removal is retried for half a second here, on a runtime with a single thread.
#[tokio::test]
async fn removing_a_stubborn_home_does_not_block_the_runtime() {
    use std::os::unix::fs::PermissionsExt as _;

    let dir = TempDir::new();
    let body = r#"printf '%s' "$HOME" >"$out/home"
mkdir "$HOME/tmp/held"; : >"$HOME/tmp/held/file"; chmod 500 "$HOME/tmp/held"; echo done"#;
    let asking = dir.probe(body, DEADLINE).run(Vec::new(), first_line);
    tokio::pin!(asking);
    let (mut last, mut longest) = (Instant::now(), Duration::ZERO);
    let answer = loop {
        tokio::select! {
            biased;
            answer = &mut asking => break answer,
            () = tokio::time::sleep(Duration::from_millis(5)) => {}
        }
        longest = longest.max(last.elapsed());
        last = Instant::now();
    };
    longest = longest.max(last.elapsed());
    let home = PathBuf::from(dir.text("home"));
    if home.exists() {
        let held = home.join("tmp/held");
        std::fs::set_permissions(held, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&home).unwrap();
    }
    assert_eq!(answer.unwrap(), "done");
    assert!(
        longest < REMOVE_PAUSE * REMOVE_ATTEMPTS * 4 / 5,
        "{longest:?}"
    );
}

#[test]
fn only_a_group_that_may_live_on_is_a_failed_kill() {
    use rustix::io::Errno;

    assert!(!group_may_survive(Errno::SRCH, false, false));
    assert!(!group_may_survive(Errno::PERM, true, true));
    assert!(group_may_survive(Errno::PERM, false, true));
    assert!(group_may_survive(Errno::PERM, true, false));
}

#[tokio::test]
async fn an_ended_child_is_noticed_and_left_unreaped() {
    let mut child = Command::new("/bin/sh")
        .args(["-c", "read -r _"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    assert!(!has_ended(&mut child));
    drop(child.stdin.take());
    let noticed = tokio::time::timeout(Duration::from_secs(20), ended(&mut child)).await;
    assert!(noticed.is_ok());
    assert!(is_running(&child.id().unwrap().to_string()));
    assert!(child.wait().await.is_ok());
}

#[derive(Clone, Default)]
struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        std::io::Write::write(&mut *self.0.lock().unwrap(), bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn listed_model(key: &str, label: &str, efforts: &[&str]) -> DiscoveredModel {
    DiscoveredModel {
        model_key: key.to_owned(),
        label: label.to_owned(),
        efforts: efforts.iter().map(|&effort| effort.to_owned()).collect(),
    }
}

fn logged(run: impl FnOnce()) -> String {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, || {
        tracing::callsite::rebuild_interest_cache();
        run();
    });
    let bytes = log.0.lock().unwrap().clone();
    String::from_utf8(bytes).unwrap()
}

/// The only test that may reach this warning: a first use on another thread could switch it off for good.
#[test]
fn a_listing_drops_repeats_keeps_known_labels_and_warns_once_about_missing_ones() {
    let table = [("a", "Known A"), ("b", "Known B")];
    let row = |key: &str, label: &str| listed_model(key, label, &[]);
    let labelled = vec![row("a", ""), row("a", "Again"), row("c", "New C")];
    let quiet = logged(|| {
        let listing = live_or_table("tool", &table, Ok(labelled.clone()));
        let expected = [("a", "Known A"), ("c", "New C")];
        assert_eq!(listing, ModelListing::from_table(&expected));
    });
    assert_eq!(quiet, "");

    let warned = logged(|| {
        let rows = [labelled, vec![row("d", ""), row("e", "\u{7}")]].concat();
        let listing = live_or_table("tool", &table, Ok(rows));
        let expected = [("a", "Known A"), ("c", "New C"), ("d", "d"), ("e", "e")];
        assert_eq!(listing, ModelListing::from_table(&expected));
    });
    assert_eq!(warned.lines().count(), 1, "{warned}");
    for field in ["model_labels_missing", "provider=\"tool\"", "count=2"] {
        assert!(warned.contains(field), "{warned}");
    }
}

#[test]
fn a_listed_model_keeps_its_efforts_and_the_table_has_none() {
    let table = [("a", "Known A")];
    let rows = vec![
        listed_model("a", "", &["low", "high"]),
        listed_model("a", "Again", &["max"]),
        listed_model("c", "New C", &[]),
    ];
    let listing = live_or_table("tool", &table, Ok(rows));
    let expected = [
        listed_model("a", "Known A", &["low", "high"]),
        listed_model("c", "New C", &[]),
    ];
    assert_eq!(listing.models, expected);

    let unusable = vec![listed_model(" ", "", &["high"])];
    let fallback = live_or_table("tool", &table, Ok(unusable));
    assert_eq!(fallback.models, [listed_model("a", "Known A", &[])]);
}

#[test]
fn a_dropped_row_degrades_the_listing() {
    let table = [("a", "Known A")];
    let row = |key: &str| listed_model(key, "Label", &[]);
    let mixed = vec![row("c"), row(" "), row("x\ny")];
    let listing = live_or_table("tool", &table, Ok(mixed));
    assert_eq!(
        listing.models,
        ModelListing::from_table(&[("c", "Label")]).models
    );
    assert_eq!(listing.degraded, ["2 listed models have no usable id"]);

    for (rows, problem) in [
        (vec![], "the command listed no models"),
        (
            vec![row("")],
            "the command listed no model with a usable id",
        ),
    ] {
        let listing = live_or_table("tool", &table, Ok(rows));
        assert_eq!(listing.models, ModelListing::from_table(&table).models);
        let expected = format!("built-in model list used: {problem}");
        assert_eq!(listing.degraded, [expected]);
    }
}
