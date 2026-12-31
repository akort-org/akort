use akort_daemon_harness::adapters::claude::McpBridge;

use super::{BRIDGE_BINARY, MCP_HMAC_KEY_FILE};

/// The `akort-mcp-bridge` installed next to this executable, run as its stdio MCP server.
pub(super) fn sibling_bridge(exe: &std::path::Path) -> Option<McpBridge> {
    let path = exe.parent()?.join(BRIDGE_BINARY);
    path.is_file().then(|| McpBridge {
        command: path.to_string_lossy().into_owned(),
        args: vec!["stdio".to_owned()],
    })
}

pub(super) fn is_executable_file(path: &std::path::Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// An executable path the sandbox can mount: canonical, existing, and a `stdio` MCP server unless the operator gave args.
pub(super) fn normalize_bridge(bridge: McpBridge) -> Result<McpBridge, String> {
    let refused = || {
        format!(
            "--mcp-bridge {}: must be the path of an existing, executable {BRIDGE_BINARY}",
            bridge.command
        )
    };
    if std::path::Path::new(&bridge.command).components().count() < 2 {
        return Err(refused());
    }
    let path = std::fs::canonicalize(&bridge.command)
        .ok()
        .filter(|path| is_executable_file(path))
        .ok_or_else(refused)?;
    let args = if bridge.args.is_empty() {
        vec!["stdio".to_owned()]
    } else {
        bridge.args
    };
    Ok(McpBridge {
        command: path.to_string_lossy().into_owned(),
        args,
    })
}

/// Loads or creates the persisted owner-only 32-byte MCP HMAC key in `state_dir`, refusing symlinks.
pub(super) fn load_or_create_mcp_hmac_key(
    state_dir: &std::path::Path,
) -> Result<zeroize::Zeroizing<[u8; 32]>, String> {
    use rand::TryRngCore;
    use std::io::Read;

    let path = state_dir.join(MCP_HMAC_KEY_FILE);
    #[cfg(unix)]
    {
        use rustix::fs::{FileType, Mode, OFlags};
        use rustix::io::Errno;
        use rustix::process::{Uid, geteuid};

        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.file_type().is_symlink()
        {
            return Err(format!(
                "MCP HMAC key {} must not be a symlink",
                path.display()
            ));
        }
        match rustix::fs::open(
            &path,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        ) {
            Ok(fd) => {
                let stat = rustix::fs::fstat(&fd)
                    .map_err(|err| format!("stat {}: {err}", path.display()))?;
                if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                    return Err(format!(
                        "MCP HMAC key {} must be a regular file",
                        path.display()
                    ));
                }
                if Uid::from_raw(stat.st_uid) != geteuid() {
                    return Err(format!(
                        "MCP HMAC key {} must be owned by the current user",
                        path.display()
                    ));
                }
                if stat.st_mode & 0o077 != 0 {
                    return Err(format!(
                        "MCP HMAC key {} must be mode 0600 (not group- or world-accessible)",
                        path.display()
                    ));
                }
                let mut buf = zeroize::Zeroizing::new(Vec::with_capacity(33));
                std::fs::File::from(fd)
                    .take(33)
                    .read_to_end(&mut buf)
                    .map_err(|err| format!("read {}: {err}", path.display()))?;
                let raw: [u8; 32] = buf.as_slice().try_into().map_err(|_| {
                    format!(
                        "MCP HMAC key {} must be 32 bytes (got {})",
                        path.display(),
                        buf.len()
                    )
                })?;
                return Ok(zeroize::Zeroizing::new(raw));
            }
            Err(Errno::NOENT) => {}
            Err(Errno::LOOP | Errno::MLINK) => {
                return Err(format!(
                    "MCP HMAC key {} must not be a symlink",
                    path.display()
                ));
            }
            Err(err) => {
                return Err(format!(
                    "open {}: {}",
                    path.display(),
                    std::io::Error::from(err)
                ));
            }
        }
    }
    #[cfg(not(unix))]
    {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(format!(
                        "MCP HMAC key {} must be a regular file, not a symlink",
                        path.display()
                    ));
                }
                let mut buf = zeroize::Zeroizing::new(Vec::with_capacity(33));
                std::fs::File::open(&path)
                    .map_err(|err| format!("open {}: {err}", path.display()))?
                    .take(33)
                    .read_to_end(&mut buf)
                    .map_err(|err| format!("read {}: {err}", path.display()))?;
                let raw: [u8; 32] = buf.as_slice().try_into().map_err(|_| {
                    format!(
                        "MCP HMAC key {} must be 32 bytes (got {})",
                        path.display(),
                        buf.len()
                    )
                })?;
                return Ok(zeroize::Zeroizing::new(raw));
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("stat {}: {err}", path.display())),
        }
    }

    let mut key = zeroize::Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng
        .try_fill_bytes(key.as_mut())
        .map_err(|err| format!("os csprng failed: {err}"))?;
    akort_daemon_kernel::ipc::write_private_file(state_dir, MCP_HMAC_KEY_FILE, key.as_slice())
        .map_err(|err| format!("persist {}: {err}", path.display()))?;
    Ok(key)
}
