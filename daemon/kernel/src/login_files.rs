//! What a provider's login looks like on disk; the account engine does all the file work.

use std::path::PathBuf;

use zeroize::Zeroizing;

/// `name` is one path component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginFile {
    pub name: &'static str,
    pub max_bytes: usize,
}

/// Path components under the account home, each made 0700; empty (`&[]`) uses the home itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginLayout {
    pub folder: &'static [&'static str],
    pub files: &'static [LoginFile],
}

/// Where a login may be found, as path components under the user's home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateFolder {
    Fixed(&'static [&'static str]),
    EachChild {
        parent: &'static [&'static str],
        max_children: usize,
        then: &'static [&'static str],
    },
}

/// Login files that can be mentioned to the owner but not copied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UncopyableTrace {
    pub folder: CandidateFolder,
    pub files: &'static [&'static str],
    /// Why this login cannot be copied, shown to the owner after a colon.
    pub reason: &'static str,
}

/// Read to identify a login, never copied. No path: the engine opens it from a folder it already verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SideFile {
    pub place: SidePlace,
    pub name: &'static str,
    pub max_bytes: usize,
}

/// `BesideFolderNamed` applies only when the login folder has that name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SidePlace {
    InsideFolder,
    BesideFolderNamed(&'static str),
}

/// Login file contents by name; zeroed on drop, and `Debug` prints names and lengths only.
pub struct LoginFiles(Vec<(&'static str, Zeroizing<Vec<u8>>)>);

impl LoginFiles {
    pub fn new(files: Vec<(&'static str, Zeroizing<Vec<u8>>)>) -> Self {
        Self(files)
    }

    pub fn get(&self, name: &str) -> Option<&[u8]> {
        self.iter()
            .find(|(file, _)| *file == name)
            .map(|(_, bytes)| bytes)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &[u8])> {
        self.0.iter().map(|(name, bytes)| (*name, bytes.as_slice()))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Debug for LoginFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LoginFiles")?;
        f.debug_map()
            .entries(self.iter().map(|(name, bytes)| (name, bytes.len())))
            .finish()
    }
}

/// The files name two different accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginConflict(pub &'static str);

/// How the owner finishes a sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginStyle {
    /// The CLI opens the browser and hears back from it by itself.
    OpensBrowser,
    /// The CLI prints a link on one of `url_hosts` and reads one pasted code.
    PasteCode { url_hosts: &'static [&'static str] },
    /// The CLI prints a sign-in link on one of `url_hosts` to stdout and finishes once approved in the browser (no pasted code).
    OpensPrintedUrl { url_hosts: &'static [&'static str] },
}

/// The official CLI a local login runs, in its isolated home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalLoginCommand {
    pub binary: PathBuf,
    pub args: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_prints_names_and_lengths_but_no_bytes() {
        let files = LoginFiles::new(vec![("auth.json", Zeroizing::new(b"sekret".to_vec()))]);
        assert_eq!(format!("{files:?}"), r#"LoginFiles{"auth.json": 6}"#);
    }

    #[test]
    fn files_are_read_by_name() {
        let files = LoginFiles::new(vec![
            ("a", Zeroizing::new(b"1".to_vec())),
            ("b", Zeroizing::new(b"22".to_vec())),
        ]);
        assert_eq!(files.get("b"), Some(&b"22"[..]));
        assert_eq!(files.get("c"), None);
        assert_eq!(files.iter().count(), 2);
        assert!(!files.is_empty());
        assert!(LoginFiles::new(Vec::new()).is_empty());
    }
}
