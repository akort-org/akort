//! A fake app-server on a socket, and records of hosts it did not launch.

#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

#[cfg(target_os = "linux")]
use super::{BINDINGS_DIR, Bindings, HOST_FILE, HostDirs, HostRecord};
use super::{MAX_FRAME_BYTES, ws};
#[cfg(target_os = "linux")]
use akort_daemon_containment::process::ProcfsHost;
#[cfg(target_os = "linux")]
use akort_daemon_kernel::test_support::TempDir;
#[cfg(target_os = "linux")]
use akort_providers::launch_record::LaunchRecord;
#[cfg(target_os = "linux")]
use akort_providers::pool::SessionBinding;

pub fn server_frame(payload: &str) -> Vec<u8> {
    let bytes = payload.as_bytes();
    let mut frame = vec![0x81];
    match bytes.len() {
        len @ 0..=125 => frame.push(len as u8),
        len @ 126..=0xFFFF => {
            frame.push(126);
            frame.extend_from_slice(&(len as u16).to_be_bytes());
        }
        len => {
            frame.push(127);
            frame.extend_from_slice(&(len as u64).to_be_bytes());
        }
    }
    frame.extend_from_slice(bytes);
    frame
}

/// Accepts one client, upgrades it and answers `initialize`; returns once `initialized` arrived.
pub async fn accept_ws(
    listener: &tokio::net::UnixListener,
) -> (BufReader<OwnedReadHalf>, OwnedWriteHalf) {
    let (stream, _) = listener.accept().await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        if line == "\r\n" {
            break;
        }
    }
    write
        .write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
        .await
        .unwrap();
    let ws::Message::Text(init) = ws::read_message(&mut reader, MAX_FRAME_BYTES)
        .await
        .unwrap()
    else {
        panic!("initialize expected");
    };
    let id = serde_json::from_str::<Value>(&init).unwrap()["id"].clone();
    let answer = json!({ "id": id, "result": { "userAgent": "x/1.0.0" } });
    write
        .write_all(&server_frame(&answer.to_string()))
        .await
        .unwrap();
    ws::read_message(&mut reader, MAX_FRAME_BYTES)
        .await
        .unwrap();
    (reader, write)
}

#[cfg(target_os = "linux")]
/// A host record for `acct`.
pub(super) fn write_host_record(dirs: &HostDirs, pid: u32, codex_home: &Path, agent_id: &str) {
    let instance = &dirs.meta;
    std::os::unix::fs::DirBuilderExt::mode(std::fs::DirBuilder::new().recursive(true), 0o700)
        .create(instance.join(BINDINGS_DIR))
        .unwrap();
    let record = HostRecord {
        socket: dirs.address.socket.clone(),
        pid,
        start_identity: ProcfsHost::start_identity(pid).expect("live pid"),
        account_key: "acct".into(),
        codex_home: codex_home.to_path_buf(),
        agent_id: agent_id.to_owned(),
        contained: false,
        worktree: "/".into(),
        kept_off: super::launcher::kept_off(),
        launch: LaunchRecord {
            attachments_readable: false,
            checkout_fence: None,
            folders: Vec::new(),
            account_generation: None,
            credential_epoch: None,
        },
    };
    std::fs::write(
        instance.join(HOST_FILE),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
    Bindings(instance).create_list().unwrap();
}

#[cfg(target_os = "linux")]
pub fn write_binding_record(instance: &Path, binding: &SessionBinding, thread_id: &str) {
    let bindings = Bindings(instance);
    bindings.reserve(binding).unwrap();
    bindings
        .update(binding, |record| record.thread_id = Some(thread_id.into()))
        .unwrap();
}

#[cfg(target_os = "linux")]
/// A stand-in host process, killed and reaped on drop.
pub struct StandInHost(pub std::process::Child);

#[cfg(target_os = "linux")]
impl StandInHost {
    pub fn spawn() -> Self {
        Self(
            std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap(),
        )
    }

    pub fn pid(&self) -> u32 {
        self.0.id()
    }

    /// Reaps the host once it exited, as init does for a host that outlived its daemon.
    pub fn reap(&mut self) {
        self.0.wait().unwrap();
    }
}

#[cfg(target_os = "linux")]
impl Drop for StandInHost {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
pub fn short_root() -> TempDir {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/akcx-{}", &id[id.len() - 8..]));
    std::fs::create_dir_all(&root).unwrap();
    TempDir(root)
}
