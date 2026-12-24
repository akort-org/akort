//! A fake app-server on a socket, and hosts recorded before containment.

#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

#[cfg(target_os = "linux")]
use super::{
    BINDINGS_DIR, BindingRecord, CodexAppServer, HOST_FILE, HostAddress, HostDirs, HostRecord,
    SOCKET_FILE, binding_file, read_record, socket_uri,
};
use super::{MAX_FRAME_BYTES, ws};
#[cfg(target_os = "linux")]
use crate::harness::pool::SessionBinding;
#[cfg(target_os = "linux")]
use crate::process::ProcfsHost;
#[cfg(target_os = "linux")]
use crate::test_support::TempDir;

pub(crate) fn server_frame(payload: &str) -> Vec<u8> {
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
pub(crate) async fn accept_ws(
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
/// A host record for `acct`; `codex_home: None` is the pre-upgrade layout, `agent_id: None` the pre-containment one.
pub(super) fn write_host_record(
    dirs: &HostDirs,
    pid: u32,
    codex_home: Option<&Path>,
    agent_id: Option<&str>,
) {
    let instance = &dirs.meta;
    std::fs::create_dir_all(instance.join(BINDINGS_DIR)).unwrap();
    let record = HostRecord {
        socket: dirs
            .address
            .instance_id
            .as_ref()
            .map(|_| dirs.address.socket.clone()),
        pid,
        start_identity: ProcfsHost::start_identity(pid).expect("live pid"),
        account_key: "acct".into(),
        codex_home: codex_home.map(Path::to_path_buf),
        agent_id: agent_id.map(str::to_owned),
        contained: false,
        worktree: None,
    };
    std::fs::write(
        instance.join(HOST_FILE),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
}

#[cfg(target_os = "linux")]
/// A pre-containment host whose records sit beside its socket in `instance`.
pub(super) fn legacy(instance: &Path) -> HostDirs {
    HostDirs {
        address: HostAddress {
            socket: instance.join(SOCKET_FILE),
            instance_id: None,
        },
        meta: instance.to_path_buf(),
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn write_binding_record(instance: &Path, binding: &SessionBinding, thread_id: &str) {
    let record = BindingRecord {
        resume_attempt_id: binding.resume_attempt_id.clone(),
        session_gen: binding.session_gen,
        session_bind_token: binding.session_bind_token.clone(),
        control_channel_uri: binding.control_channel_uri.clone(),
        thread_id: Some(thread_id.into()),
        unbound: false,
    };
    std::fs::write(
        instance
            .join(BINDINGS_DIR)
            .join(binding_file(&binding.session_bind_token)),
        serde_json::to_vec(&record).unwrap(),
    )
    .unwrap();
}

#[cfg(target_os = "linux")]
/// A stand-in pre-upgrade host process, killed and reaped on drop.
pub(crate) struct LegacyHost(pub std::process::Child);

#[cfg(target_os = "linux")]
impl LegacyHost {
    pub(crate) fn spawn() -> Self {
        Self(
            std::process::Command::new("sleep")
                .arg("60")
                .spawn()
                .unwrap(),
        )
    }

    pub(crate) fn pid(&self) -> u32 {
        self.0.id()
    }

    /// Reaps the host once it exited, as init does for a host that outlived its daemon.
    pub(crate) fn reap(&mut self) {
        self.0.wait().unwrap();
    }
}

#[cfg(target_os = "linux")]
impl Drop for LegacyHost {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn short_root() -> TempDir {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = PathBuf::from(format!("/tmp/akcx-{}", &id[id.len() - 8..]));
    std::fs::create_dir_all(&root).unwrap();
    TempDir(root)
}

/// The record a pre-containment host left in `instance`; `codex_home: None` is the pre-upgrade layout.
#[cfg(target_os = "linux")]
pub(crate) fn write_legacy_record(instance: &Path, pid: u32, codex_home: Option<&Path>) {
    write_host_record(&legacy(instance), pid, codex_home, None);
}

/// The control socket of a pre-containment host.
#[cfg(target_os = "linux")]
pub(crate) fn legacy_socket(instance: &Path) -> PathBuf {
    legacy(instance).address.socket
}

#[cfg(target_os = "linux")]
pub(crate) fn channel_uri(socket: &Path) -> String {
    socket_uri(socket)
}

/// The next message, if it is text.
#[cfg(target_os = "linux")]
pub(crate) async fn read_text(reader: &mut BufReader<OwnedReadHalf>) -> Option<String> {
    match ws::read_message(reader, MAX_FRAME_BYTES).await.unwrap() {
        ws::Message::Text(text) => Some(text),
        _ => None,
    }
}

/// A binding record as `instance` stores it.
#[cfg(target_os = "linux")]
pub(crate) struct StoredBinding {
    pub binding: SessionBinding,
    pub thread_id: Option<String>,
    pub unbound: bool,
}

#[cfg(target_os = "linux")]
pub(crate) fn read_stored_binding(
    instance: &Path,
    session_bind_token: &str,
) -> Option<StoredBinding> {
    let path = instance
        .join(BINDINGS_DIR)
        .join(binding_file(session_bind_token));
    let record = read_record(&path).unwrap()?;
    Some(StoredBinding {
        binding: record.binding(),
        thread_id: record.thread_id,
        unbound: record.unbound,
    })
}

/// Whether the supervisor holds the session bound by `session_bind_token`.
#[cfg(target_os = "linux")]
pub(crate) fn holds_session(codex: &CodexAppServer, session_bind_token: &str) -> bool {
    codex.sessions.lock().contains_key(session_bind_token)
}
