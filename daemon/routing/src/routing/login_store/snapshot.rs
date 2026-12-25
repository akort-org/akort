//! What the login files of an account home were before a sign-in, so that an old login never passes for a new one.

use std::path::Path;

use akort_daemon_kernel::login_files::LoginFiles;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::folder::{CheckedDir, FolderRule, Problem, Refused};
use super::{FoundLogin, plain_absolute};
use crate::routing::accounts::AccountError;
use crate::routing::provider_port::AccountProviders;

#[derive(PartialEq, Eq)]
struct Mark {
    name: &'static str,
    /// Device and inode.
    file: Option<(u64, u64)>,
    content: [u8; 32],
}

/// Holds digests only.
#[derive(Default)]
pub struct LoginSnapshot(Vec<Mark>);

fn file_id(folder: &CheckedDir, name: &Path) -> Result<Option<(u64, u64)>, Refused> {
    let Some(file) = folder.open_file(name)? else {
        return Ok(None);
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let unreadable =
            |error: std::io::Error| Refused::new(name, Problem::Unreadable(error.kind()));
        let meta = file.metadata().map_err(unreadable)?;
        Ok(Some((meta.dev(), meta.ino())))
    }
    #[cfg(not(unix))]
    {
        drop(file);
        Ok(None)
    }
}

/// Blocking. A file that no login could be read from, such as a link, leaves no mark: whatever is readable there later is new.
/// One that merely failed to read is an error, because it may be readable again unchanged.
pub fn snapshot_home_login(
    port: &dyn AccountProviders,
    provider: &str,
    home: &Path,
    uid: u32,
) -> Result<LoginSnapshot, AccountError> {
    let Some(layout) = port.login_layout(provider) else {
        return Ok(LoginSnapshot::default());
    };
    let home = plain_absolute(home, "home_path")?;
    let known = |refused: &Refused| {
        !matches!(
            refused.problem,
            Problem::Unreadable(_) | Problem::Changed | Problem::UnsupportedPlatform
        )
    };
    let folder = CheckedDir::open_exact(&home, uid, FolderRule::OwnedByUser)
        .and_then(|home| home.open_below(layout.folder.as_slice()));
    let mut marks = Vec::new();
    let read_all = || {
        let folder = match folder {
            Ok(Some(folder)) => folder,
            Ok(None) => return Ok(()),
            Err(refused) if known(&refused) => return Ok(()),
            Err(refused) => return Err(refused),
        };
        for file in layout.files {
            let name = Path::new(file.name);
            let read = file_id(&folder, name).and_then(|id| {
                let bytes = folder.read_file(name, file.max_bytes, &mut { usize::MAX })?;
                Ok(bytes.map(|bytes| (id, bytes)))
            });
            match read {
                Ok(Some((id, bytes))) => marks.push(Mark {
                    name: file.name,
                    file: id,
                    content: Sha256::digest(bytes.as_slice()).into(),
                }),
                Ok(None) => {}
                Err(refused) if known(&refused) => {}
                Err(refused) => return Err(refused),
            }
        }
        Ok(())
    };
    read_all().map_err(|refused| AccountError::Invalid {
        field: "home_path",
        reason: refused.to_string(),
    })?;
    Ok(LoginSnapshot(marks))
}

impl FoundLogin {
    /// Only the files that are not what `before` saw: another file, or other content.
    pub fn written_since(&self, before: &LoginSnapshot) -> Result<LoginFiles, AccountError> {
        let mut written = Vec::new();
        for (name, bytes) in self.files().iter() {
            let file = file_id(&self.folder, Path::new(name)).map_err(|refused| {
                AccountError::Invalid {
                    field: "home_path",
                    reason: refused.to_string(),
                }
            })?;
            let now = Mark {
                name,
                file,
                content: Sha256::digest(bytes).into(),
            };
            if !before.0.contains(&now) {
                written.push((name, Zeroizing::new(bytes.to_vec())));
            }
        }
        Ok(LoginFiles::new(written))
    }
}

#[cfg(all(test, unix))]
mod tests;
