//! What the login files of an account home were before a sign-in, so that an old login never passes for a new one.

use std::path::Path;

use akort_daemon_kernel::login_files::LoginFiles;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::folder::{CheckedDir, FileId, FolderRule, Problem, Refused};
use super::{FoundLogin, Origin, plain_absolute};
use crate::routing::accounts::AccountError;
use crate::routing::provider_port::AccountProviders;

#[derive(PartialEq, Eq)]
enum Mark {
    File {
        name: &'static str,
        file: FileId,
        content: [u8; 32],
    },
    /// The provider's own mark of the sign-in, kept also when nobody is signed in.
    Derived([u8; 32]),
}

/// Holds digests only.
#[derive(Default)]
pub struct LoginSnapshot(Vec<Mark>);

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
        .and_then(|home| home.open_below(layout.folder));
    let mut marks = Vec::new();
    let read_all = || {
        let folder = match folder {
            Ok(Some(folder)) => folder,
            Ok(None) => return Ok(()),
            Err(refused) if known(&refused) => return Ok(()),
            Err(refused) => return Err(refused),
        };
        // Any failure here is an error: the same login may well be readable again after the sign-in.
        if let Some((_, mark)) = folder.derived_login(port, provider)? {
            marks.push(Mark::Derived(mark));
        }
        for file in layout.files {
            let name = Path::new(file.name);
            let read = folder.read_identified(name, file.max_bytes, &mut { usize::MAX });
            match read {
                Ok(Some((id, bytes))) => marks.push(Mark::File {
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

impl LoginSnapshot {
    /// The first derived login of a home is old too when it only repeats a file, as after a CLI moved its files into a database.
    fn saw_derived(&self, mark: [u8; 32], name: &str, content: [u8; 32]) -> bool {
        let mut derived = self
            .0
            .iter()
            .filter(|seen| matches!(seen, Mark::Derived(_)));
        match derived.next() {
            Some(seen) => *seen == Mark::Derived(mark),
            None => self.0.iter().any(|seen| {
                matches!(seen, Mark::File { name: of, content: was, .. } if *of == name && *was == content)
            }),
        }
    }
}

impl FoundLogin {
    /// Only the files that are not what `before` saw: another file, or other content.
    pub fn written_since(&self, before: &LoginSnapshot) -> LoginFiles {
        let mut written = Vec::new();
        for (index, (name, bytes)) in self.files().iter().enumerate() {
            let content: [u8; 32] = Sha256::digest(bytes).into();
            let old = match &self.origin {
                Origin::Files(ids) => before.0.contains(&Mark::File {
                    name,
                    file: ids[index].1,
                    content,
                }),
                Origin::Derived(mark) => before.saw_derived(*mark, name, content),
            };
            if !old {
                written.push((name, Zeroizing::new(bytes.to_vec())));
            }
        }
        LoginFiles::new(written)
    }
}

#[cfg(all(test, unix))]
mod tests;
