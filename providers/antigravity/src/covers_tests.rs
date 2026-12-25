use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::fs::symlink;
use std::os::unix::net::UnixListener;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use akort_daemon_kernel::login_files::LocalLoginCommand;
use akort_providers::pool::{PoolError, RuntimeAdapter};
use serde_json::{Value, json};

use super::*;
use crate::isolation::KeyringIsolation;
use crate::test_support::{ACCOUNT, World, has_bwrap, key, write_executable};

/// For every line it reads: which of the given sockets answer, and what is in the given folders.
const PROBE: &str = r#"#!/usr/bin/env python3
import json, os, socket, sys
def look(path):
    if os.path.isdir(path):
        return sorted(os.listdir(path))
    try:
        socket.socket(socket.AF_UNIX).connect(path)
        return True
    except OSError:
        return False
for _ in sys.stdin:
    print(json.dumps({
        "saw": [look(path) for path in sys.argv[1:]],
        "env": {name: value for name, value in os.environ.items() if name.startswith("T_") or name in (
            "DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR", "DISPLAY", "WAYLAND_DISPLAY",
            "XAUTHORITY", "GNOME_KEYRING_CONTROL", "KDE_FULL_SESSION", "BROWSER")},
        "cwd": os.getcwd(),
    }), flush=True)
"#;

struct Probe {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Probe {
    /// Wrapped with `covers`, or as it is.
    fn start(world: &World, covers: Option<&Covers>, looks: &[&Path]) -> Self {
        let binary = world.bin().join("probe");
        write_executable(&binary, PROBE);
        let bare = LocalLoginCommand {
            binary,
            args: looks.iter().map(|path| text(path).unwrap()).collect(),
        };
        let command = match covers {
            None => bare,
            Some(covers) => KeyringIsolation::Bwrap("/usr/bin/bwrap".into())
                .wrap(bare, &world.root.join("account"), covers)
                .unwrap(),
        };
        let mut child = Command::new(&command.binary)
            .args(&command.args)
            .env("T_KEPT", "1")
            .envs(
                [
                    "DBUS_SESSION_BUS_ADDRESS",
                    "XDG_RUNTIME_DIR",
                    "DISPLAY",
                    "WAYLAND_DISPLAY",
                    "XAUTHORITY",
                    "GNOME_KEYRING_CONTROL",
                    "KDE_FULL_SESSION",
                    "BROWSER",
                ]
                .map(|name| (name, "leak")),
            )
            .current_dir(world.root.join("work"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            stdin: child.stdin.take().unwrap(),
            stdout: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn look(&mut self) -> Value {
        self.stdin.write_all(b"\n").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn socket(path: &Path) -> UnixListener {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    UnixListener::bind(path).unwrap()
}

#[test]
fn sockets_made_after_the_launch_stay_out_of_reach() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    // On the first launch not even the user's own folder exists yet.
    for user_folder_exists in [false, true] {
        let user = world.run_user().join(user_folder_exists.to_string());
        let (bus, keyring) = (user.join("bus"), user.join("keyring/control"));
        if user_folder_exists {
            std::fs::create_dir(&user).unwrap();
        }
        let covers = Covers::find(&world.desktop(), &[]).unwrap();
        let mut wrapped = Probe::start(&world, Some(&covers), &[&bus, &keyring]);
        assert_eq!(wrapped.look()["saw"], json!([false, false]));
        let _open = [socket(&bus), socket(&keyring)];
        assert_eq!(wrapped.look()["saw"], json!([false, false]));
        let mut bare = Probe::start(&world, None, &[&bus, &keyring]);
        assert_eq!(bare.look()["saw"], json!([true, true]));
    }
}

#[test]
fn a_bus_that_is_bound_again_stays_out_of_reach_and_the_agent_socket_within() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    let user = world.run_user().join("1");
    let (bus, agent) = (user.join("bus"), user.join("ssh/agent"));
    let first = socket(&bus);
    let _agent = socket(&agent);
    let desktop = Desktop {
        ssh_socket: Some(agent.clone()),
        ..world.desktop()
    };
    let covers = Covers::find(&desktop, &[]).unwrap();
    assert_eq!(
        covers.notes,
        [
            "antigravity_ssh_agent_bound",
            "antigravity_user_home_unknown"
        ]
    );
    let mut wrapped = Probe::start(&world, Some(&covers), &[&bus, &agent, &user]);
    let expected = json!([false, true, ["ssh"]]);
    assert_eq!(wrapped.look()["saw"], expected);
    drop(first);
    std::fs::remove_file(&bus).unwrap();
    let _second = socket(&bus);
    assert_eq!(wrapped.look()["saw"], expected);
}

#[test]
fn the_session_variables_are_gone_and_everything_else_is_as_before() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    let covers = Covers::find(&world.desktop(), &[]).unwrap();
    let seen = Probe::start(&world, Some(&covers), &[]).look();
    let bus = world.root.join("account/.no-session-bus");
    let address = format!("unix:path={}", bus.display());
    assert_eq!(
        seen["env"],
        json!({ "T_KEPT": "1", "DBUS_SESSION_BUS_ADDRESS": address, "BROWSER": "false" })
    );
    assert_eq!(seen["cwd"], Probe::start(&world, None, &[]).look()["cwd"]);
}

#[test]
fn live_logins_look_empty_inside_and_stay_unchanged_outside() {
    if !has_bwrap() {
        return;
    }
    let world = World::new();
    let home = world.user_home();
    let mut folders: Vec<PathBuf> = LIVE_FOLDERS
        .iter()
        .map(|parts| home.join(parts.iter().collect::<PathBuf>()))
        .collect();
    for folder in &folders[1..] {
        std::fs::create_dir_all(folder).unwrap();
    }
    let elsewhere = world.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, &folders[0]).unwrap();
    for folder in &folders {
        std::fs::write(folder.join("login"), "live").unwrap();
    }
    let tools = home.join(".t3/tools");
    std::fs::create_dir(&tools).unwrap();
    std::fs::write(tools.join("cli"), "").unwrap();
    folders.push(tools);
    let looks: Vec<&Path> = folders.iter().map(PathBuf::as_path).collect();

    let covers = Covers::find(&world.desktop(), &[&home]).unwrap();
    let inside = Probe::start(&world, Some(&covers), &looks).look();
    assert_eq!(inside["saw"], json!([[], [], [], [], [], ["cli"]]));
    for folder in &folders[..5] {
        let login = std::fs::read_to_string(folder.join("login")).unwrap();
        assert_eq!(login, "live");
    }
}

#[test]
fn a_runtime_folder_elsewhere_is_covered_too() {
    let world = World::new();
    let own = world.root.join("own");
    let find = |runtime_dir: &Path| {
        let desktop = Desktop {
            runtime_dir: Some(runtime_dir.into()),
            ..world.desktop()
        };
        Covers::find(&desktop, &[&world.user_home()])
    };
    let absent = find(&own).unwrap();
    assert_eq!(absent.folders, [world.run_user()]);
    assert_eq!(absent.notes, ["antigravity_no_runtime_dir"]);
    std::fs::create_dir(&own).unwrap();
    assert_eq!(find(&own).unwrap().folders, [own.clone(), world.run_user()]);
    let nested = world.run_user().join("1");
    std::fs::create_dir(&nested).unwrap();
    assert_eq!(find(&nested).unwrap().folders, [world.run_user()]);
    let link = world.root.join("link");
    symlink(&nested, &link).unwrap();
    assert_eq!(find(&link).unwrap().folders, [world.run_user()]);
    assert!(find(Path::new("own")).unwrap_err().contains("absolute"));
    let file = world.root.join("file");
    std::fs::write(&file, "").unwrap();
    assert!(find(&file).unwrap_err().contains("cannot be closed off"));

    std::fs::remove_dir_all(world.run_user()).unwrap();
    let none = Covers::find(&world.desktop(), &[&world.user_home()]).unwrap();
    assert!(none.folders.is_empty());
    assert_eq!(none.notes, ["antigravity_no_run_user"]);
}

#[test]
fn only_a_plain_agent_socket_is_put_back() {
    let world = World::new();
    let user = world.run_user().join("1");
    let bound = |path: &Path| {
        let desktop = Desktop {
            ssh_socket: Some(path.into()),
            ..world.desktop()
        };
        Covers::find(&desktop, &[]).unwrap().ssh_socket
    };
    let agent = user.join("agent");
    let _agent = socket(&agent);
    assert_eq!(bound(&agent), Some(agent.clone()));
    for name in [
        "bus",
        "dbus-1/x",
        "keyring/ssh",
        "gcr/ssh",
        "kwalletd6.socket",
    ] {
        let _open = socket(&user.join(name));
        assert_eq!(bound(&user.join(name)), None, "{name}");
    }
    let (link, folder) = (user.join("link"), user.join("folder"));
    symlink(user.join("bus"), &link).unwrap();
    symlink(&user, &folder).unwrap();
    std::fs::write(user.join("file"), "").unwrap();
    for path in [
        link,
        folder.join("agent"),
        user.join("file"),
        user.join("none"),
    ] {
        assert_eq!(bound(&path), None, "{}", path.display());
    }
    let outside = world.root.join("agent");
    let _outside = socket(&outside);
    assert_eq!(bound(&outside), None, "it was never covered");
}

#[tokio::test]
async fn a_launch_that_would_lose_something_it_needs_is_refused() {
    let world = World::new();
    world.register(ACCOUNT).await;
    let agent = world.agent(true);
    let work = world.root.join("work");
    let link = world.root.join("link");
    symlink(&work, &link).unwrap();
    for (runtime_dir, cwd, what) in [
        (world.state_dir(), &work, "Akort's state folder"),
        (world.root.clone(), &work, "Akort's state folder"),
        (work.clone(), &work, "the worktree"),
        (work.clone(), &link, "the worktree"),
        (world.bin(), &work, "the Antigravity CLI"),
    ] {
        let mut launch = world.managed_launch(agent.clone());
        launch.desktop.runtime_dir = Some(runtime_dir);
        let host = std::sync::Arc::new(akort_daemon_containment::process::ProcfsHost);
        let runtime = crate::AcpRuntime::managed(host, world.config(), launch);
        let mut spec = world.spec();
        spec.cwd = cwd.clone();
        match runtime.prepare(&key("a"), &spec).await {
            Err(PoolError::LaunchRefused(reason)) => {
                assert!(reason.contains(&format!("it holds {what}")), "{reason}");
            }
            other => panic!("not refused: {other:?}"),
        }
        assert_eq!(world.agent_args(), None);
    }
}
