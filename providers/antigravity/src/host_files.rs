//! Where hosts keep their files, and the only way to them: an exact path below the state dir, never through a link.

use std::io::Write as _;
use std::path::{MAIN_SEPARATOR, Path, PathBuf};

use akort_daemon_routing::routing::login_store::{FolderRule, open_dir_below};
use akort_providers::pool::PoolError;

const URI_SCHEME: &str = "acp-fifo://";
pub(crate) const HOSTS_DIR: &str = "acp-hosts";
pub(crate) const HOST_FILE: &str = "host.json";
pub(crate) const BINDINGS_FILE: &str = "bindings.json";

/// `<state>/acp-hosts/<name>`, which holds one kind of host.
#[derive(Debug, Clone)]
pub(crate) struct HostRoot {
    state_dir: PathBuf,
    name: String,
}

/// The folder of one host: `<root>/<slot>/<instance>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostFolder {
    pub(crate) slot: String,
    pub(crate) path: PathBuf,
}

impl HostRoot {
    /// Hosts that run on whatever login the agent finds.
    pub(crate) fn open(state_dir: &Path, adapter_key: &str) -> Self {
        Self {
            state_dir: state_dir.to_path_buf(),
            name: adapter_key.to_owned(),
        }
    }

    /// Hosts kept from the keyring; nothing that was started any other way has ever been put here.
    pub(crate) fn sealed(state_dir: &Path, adapter_key: &str) -> Self {
        Self::open(state_dir, &format!("{adapter_key}-sealed"))
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.state_dir.join(HOSTS_DIR).join(&self.name)
    }

    pub(crate) fn folder(&self, slot: &str, instance: &str) -> HostFolder {
        HostFolder {
            slot: slot.to_owned(),
            path: self.path().join(slot).join(instance),
        }
    }

    /// Makes the folder of a new host, unless something on the way leads elsewhere.
    pub(crate) fn create(&self, folder: &HostFolder) -> Result<(), PoolError> {
        std::fs::create_dir_all(&folder.path).map_err(|error| {
            let shown = folder.path.display();
            PoolError::Launch(format!("acp: create host dir {shown}: {error}"))
        })?;
        self.check(folder)
    }

    /// Compares text, because path components would hide a trailing slash and `.`.
    pub(crate) fn parse(&self, uri: &str) -> Option<HostFolder> {
        let root = uri_of(&self.path());
        let below = uri.strip_prefix(&root)?.strip_prefix(MAIN_SEPARATOR)?;
        let (slot, instance) = below.split_once(MAIN_SEPARATOR)?;
        [slot, instance]
            .iter()
            .all(|name| {
                !matches!(*name, "" | "." | "..") && !name.contains(['/', MAIN_SEPARATOR, '\0'])
            })
            .then(|| self.folder(slot, instance))
    }

    /// Refuses a host folder that is reached through a link or belongs to another user.
    pub(crate) fn check(&self, folder: &HostFolder) -> Result<(), PoolError> {
        let refused = |problem: String| {
            PoolError::Launch(format!(
                "acp: host folder {}: {problem}",
                folder.path.display()
            ))
        };
        let below = folder
            .path
            .strip_prefix(&self.state_dir)
            .map_err(|error| refused(error.to_string()))?;
        let below: Vec<_> = below.components().collect();
        match open_dir_below(
            &self.state_dir,
            &below,
            current_uid(),
            FolderRule::OwnedByUser,
        ) {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(refused("does not exist".into())),
            Err(error) => Err(refused(error.to_string())),
        }
    }
}

pub(crate) fn uri_of(dir: &Path) -> String {
    format!("{URI_SCHEME}{}", dir.display())
}

pub(crate) fn current_uid() -> u32 {
    #[cfg(unix)]
    return rustix::process::geteuid().as_raw();
    #[cfg(not(unix))]
    0
}

/// Reads one of a host's own files; a link or anything but a regular file is an error.
pub(crate) fn read(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;

    let mut options = std::fs::OpenOptions::new();
    let mut file = no_follow(options.read(true)).open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn write_durably(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    let mut file = no_follow(options.write(true).create(true).truncate(true)).open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    // Windows cannot open a directory as a file; NTFS rename durability needs no directory sync.
    #[cfg(unix)]
    if let Some(parent) = path.parent() {
        std::fs::File::open(parent)?.sync_all()?;
    }
    Ok(())
}

/// Also never waits for the other end of a FIFO.
fn no_follow(options: &mut std::fs::OpenOptions) -> &std::fs::OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let flags = rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK;
        options.custom_flags(flags.bits().cast_signed());
    }
    options
}

#[cfg(all(test, unix))]
#[path = "host_files_tests.rs"]
mod tests;
