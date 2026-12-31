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
pub struct LoginSnapshot {
    marks: Vec<Mark>,
    /// The provider's own reading of the folder failed, so nothing tells its old login from a new one.
    derived_unreadable: bool,
}

/// Blocking. What cannot be read leaves no mark, so whatever is readable there later counts as new: an old login that is broken
/// must not keep its owner from signing in again. An error only says that `home` cannot be looked at in principle.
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
    let mut before = LoginSnapshot::default();
    let folder = CheckedDir::open_exact(&home, uid, FolderRule::OwnedByUser)
        .and_then(|home| home.open_below(layout.folder));
    let folder = match folder {
        Ok(Some(folder)) => folder,
        Ok(None) => return Ok(before),
        Err(refused) => {
            unreadable(provider, refused)?;
            before.derived_unreadable = true;
            return Ok(before);
        }
    };
    match folder.derived_login(port, provider) {
        Ok(Some((_, mark))) => before.marks.push(Mark::Derived(mark)),
        Ok(None) => {}
        Err(refused) => {
            unreadable(provider, refused)?;
            before.derived_unreadable = true;
        }
    }
    for file in layout.files {
        let name = Path::new(file.name);
        match folder.read_identified(name, file.max_bytes, &mut { usize::MAX }) {
            Ok(Some((id, bytes))) => before.marks.push(Mark::File {
                name: file.name,
                file: id,
                content: Sha256::digest(bytes.as_slice()).into(),
            }),
            Ok(None) => {}
            Err(refused) => unreadable(provider, refused)?,
        }
    }
    Ok(before)
}

/// Reports an old login that could not be read; an error where the platform can read none, before or after a sign-in.
fn unreadable(provider: &str, refused: Refused) -> Result<(), AccountError> {
    if refused.problem == Problem::UnsupportedPlatform {
        return Err(AccountError::Invalid {
            field: "home_path",
            reason: refused.to_string(),
        });
    }
    tracing::warn!(
        code = "old_login_unreadable",
        provider,
        %refused,
        "the login from before a sign-in could not be read; any readable login after it counts as new"
    );
    Ok(())
}

impl LoginSnapshot {
    /// The first derived login of a home is old too when it only repeats a file, as after a CLI moved its files into a database.
    fn saw_derived(&self, mark: [u8; 32], name: &str, content: [u8; 32]) -> bool {
        let mut derived = self
            .marks
            .iter()
            .filter(|seen| matches!(seen, Mark::Derived(_)));
        match derived.next() {
            Some(seen) => *seen == Mark::Derived(mark),
            None if self.derived_unreadable => false,
            None => self.marks.iter().any(|seen| {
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
                Origin::Files(ids) => before.marks.contains(&Mark::File {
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
