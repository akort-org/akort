// SPDX-License-Identifier: AGPL-3.0-only
//! Finds the CLI logins below the user's home. Blocking; reads only. Whatever is left out has an issue row.

#[cfg(all(test, unix))]
mod tests;

use std::fmt;
use std::path::{Path, PathBuf};

use akort_daemon_kernel::login_files::{CandidateFolder, LoginLayout, UncopyableTrace};
use akort_proto::upstream_identity::{UpstreamIdentity, is_derived_identity};
use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};

use super::login_store::{CheckedDir, FolderRule, FoundLogin};
use super::provider_port::AccountProviders;

pub const MAX_LOGINS: usize = 64;
/// The last row says how many are missing.
pub const MAX_ISSUES: usize = 64;
pub const MAX_KEYS_PER_LOGIN: usize = 16;
pub const MAX_SOURCE_PATH_BYTES: usize = 4096;
pub const MAX_REASON_BYTES: usize = 512;
/// Login files and traces together.
const MAX_LOGIN_BYTES: usize = 16 * 1024 * 1024;
/// All side files together.
const MAX_SIDE_BYTES: usize = 16 * 1024 * 1024;
const MAX_TRACE_FILE_BYTES: usize = 1024 * 1024;
const MAX_FOLDER_ENTRIES: usize = 4096;

/// A login the host can copy from `source_path`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannedLogin {
    pub provider: &'static str,
    pub source_path: String,
    /// Strongest first; empty when the login names no account.
    pub keys: Vec<UpstreamIdentity>,
}

/// `provider` and `source_path` are empty when the issue concerns the whole scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoginIssue {
    pub provider: &'static str,
    pub source_path: String,
    pub reason: String,
    /// Signed in here, but this login cannot be copied.
    pub uncopyable: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoginScan {
    pub logins: Vec<ScannedLogin>,
    pub issues: Vec<LoginIssue>,
}

pub fn scan_logins(port: &dyn AccountProviders, user_home: Option<&Path>, uid: u32) -> LoginScan {
    let mut scan = Scanner {
        port,
        logins: Vec::new(),
        issues: Vec::new(),
        login_budget: MAX_LOGIN_BYTES,
        side_budget: MAX_SIDE_BYTES,
    };
    let Some(home) = user_home else {
        scan.issue("", Path::new(""), "no home folder is known to search");
        return scan.finish();
    };
    if home.to_str().is_none() {
        scan.issue("", home, "the home folder's path is not valid UTF-8");
        return scan.finish();
    }
    let home = match CheckedDir::open_base(home, uid, FolderRule::OwnedByUser) {
        Ok(dir) => dir,
        Err(refused) => {
            scan.issue("", home, refused);
            return scan.finish();
        }
    };
    let catalog = port.catalog();
    if catalog.entries().is_empty() {
        scan.issue(
            "",
            Path::new(""),
            "this host has no providers to search for",
        );
    }
    for entry in catalog.entries() {
        let provider = entry.meta.account_key;
        match port.login_layout(provider) {
            Some(layout) => {
                for candidate in port.login_candidates(provider) {
                    for folder in scan.folders(provider, &home, candidate) {
                        scan.login(provider, layout, folder);
                    }
                }
            }
            None => {
                for trace in entry.meta.uncopyable_traces {
                    for folder in scan.folders(provider, &home, &trace.folder) {
                        scan.trace(provider, trace, &folder);
                    }
                }
            }
        }
    }
    scan.finish()
}

struct Scanner<'a> {
    port: &'a dyn AccountProviders,
    logins: Vec<ScannedLogin>,
    issues: Vec<LoginIssue>,
    login_budget: usize,
    side_budget: usize,
}

impl Scanner<'_> {
    fn issue(&mut self, provider: &'static str, path: &Path, reason: impl fmt::Display) {
        self.push_issue(provider, path, reason, false);
    }

    fn push_issue(
        &mut self,
        provider: &'static str,
        path: &Path,
        reason: impl fmt::Display,
        uncopyable: bool,
    ) {
        let issue = LoginIssue {
            provider,
            source_path: cut(path.display().to_string(), MAX_SOURCE_PATH_BYTES),
            reason: cut(reason.to_string(), MAX_REASON_BYTES),
            uncopyable,
        };
        // Two candidates may list the same parent folder.
        if !self.issues.contains(&issue) {
            self.issues.push(issue);
        }
    }

    /// The folders of `candidate` that exist, best first.
    fn folders(
        &mut self,
        provider: &'static str,
        home: &CheckedDir,
        candidate: &CandidateFolder,
    ) -> Vec<CheckedDir> {
        let (parent, max_children, then) = match candidate {
            CandidateFolder::Fixed(parts) => {
                let found = self.open(provider, home, parts);
                return found.into_iter().collect();
            }
            CandidateFolder::EachChild {
                parent,
                max_children,
                then,
            } => (parent, *max_children, then),
        };
        let Some(parent) = self.open(provider, home, parent) else {
            return Vec::new();
        };
        let children = match parent.children(MAX_FOLDER_ENTRIES) {
            Ok(children) => children,
            Err(refused) => {
                self.issue(provider, parent.path(), refused);
                return Vec::new();
            }
        };
        if !children.complete {
            let reason =
                format!("holds more than {MAX_FOLDER_ENTRIES} entries; the rest were not searched");
            self.issue(provider, parent.path(), reason);
        }
        if children.names.len() > max_children {
            let left = children.names.len() - max_children;
            let reason =
                format!("only the first {max_children} folders were searched; {left} were not");
            self.issue(provider, parent.path(), reason);
        }
        let mut folders = Vec::new();
        for name in children.names.iter().take(max_children) {
            let mut parts = vec![Path::new(name)];
            parts.extend(then.iter().map(Path::new));
            folders.extend(self.open(provider, &parent, &parts));
        }
        folders
    }

    /// `None` when the folder does not exist, or when it was refused and has its issue row.
    fn open(
        &mut self,
        provider: &'static str,
        from: &CheckedDir,
        parts: &[impl AsRef<Path>],
    ) -> Option<CheckedDir> {
        from.open_below(parts).unwrap_or_else(|refused| {
            let wanted: PathBuf = parts.iter().map(AsRef::as_ref).collect();
            self.issue(provider, &from.path().join(wanted), refused);
            None
        })
    }

    fn login(&mut self, provider: &'static str, layout: &'static LoginLayout, folder: CheckedDir) {
        let path = folder.path().to_path_buf();
        let found = match FoundLogin::read(provider, layout, folder, &mut self.login_budget) {
            Ok(Some(found)) => found,
            Ok(None) => return,
            Err(refused) => return self.issue(provider, &path, refused),
        };
        if let Err(reason) = self.port.check_login(provider, found.files()) {
            return self.issue(provider, &path, reason);
        }
        let source_path = match path.to_str() {
            Some(text) if text.len() <= MAX_SOURCE_PATH_BYTES => text.to_owned(),
            Some(_) => return self.issue(provider, &path, "the folder's path is too long"),
            None => return self.issue(provider, &path, "the folder's path is not valid UTF-8"),
        };
        let identified = match found.identify_within(self.port, &mut self.side_budget) {
            Ok(identified) => identified,
            Err(conflict) => return self.issue(provider, &path, conflict.0),
        };
        for refused in identified.skipped {
            self.issue(provider, &path, refused);
        }
        let mut keys = identified.keys;
        let all = keys.len();
        keys.retain(|identity| is_derived_identity(&identity.key));
        if keys.len() < all {
            let reason = format!("{} account keys have an unknown form", all - keys.len());
            self.issue(provider, &path, reason);
        }
        self.logins.push(ScannedLogin {
            provider,
            source_path,
            keys,
        });
    }

    fn trace(&mut self, provider: &'static str, trace: &UncopyableTrace, folder: &CheckedDir) {
        for file in trace.files {
            let bytes = folder.read_file(
                Path::new(file),
                MAX_TRACE_FILE_BYTES,
                &mut self.login_budget,
            );
            let signed_in = match bytes {
                Ok(None) => continue,
                Ok(Some(bytes)) => holds_any_key(&bytes),
                Err(refused) => {
                    self.issue(provider, folder.path(), refused);
                    continue;
                }
            };
            match signed_in {
                Ok(true) => {
                    let reason = "this login was found, but it cannot be copied";
                    return self.push_issue(provider, folder.path(), reason, true);
                }
                // A signed-out CLI leaves `{}`.
                Ok(false) => {}
                Err(_) => {
                    let reason = format!("{file} is not a JSON object");
                    self.issue(provider, folder.path(), reason);
                }
            }
        }
    }

    fn finish(mut self) -> LoginScan {
        let mut logins: Vec<ScannedLogin> = Vec::new();
        for login in std::mem::take(&mut self.logins) {
            let same = logins.iter().any(|kept| {
                kept.provider == login.provider
                    && kept
                        .keys
                        .iter()
                        .any(|key| login.keys.iter().any(|other| other.key == key.key))
            });
            if !same {
                logins.push(login);
            }
        }
        if logins.len() > MAX_LOGINS {
            let left = logins.len() - MAX_LOGINS;
            logins.truncate(MAX_LOGINS);
            let reason = format!("{left} more logins were found, but are not listed");
            self.issue("", Path::new(""), reason);
            // First, so that the issue cap cannot hide it.
            self.issues.rotate_right(1);
        }
        for login in &mut logins {
            if login.keys.len() > MAX_KEYS_PER_LOGIN {
                let left = login.keys.len() - MAX_KEYS_PER_LOGIN;
                login.keys.truncate(MAX_KEYS_PER_LOGIN);
                let reason = format!("{left} more account keys of this login are not listed");
                self.issue(login.provider, Path::new(&login.source_path), reason);
            }
        }
        if self.issues.len() > MAX_ISSUES {
            let left = self.issues.len() - (MAX_ISSUES - 1);
            self.issues.truncate(MAX_ISSUES - 1);
            let reason = format!("{left} more problems are not listed");
            self.issue("", Path::new(""), reason);
        }
        LoginScan {
            logins,
            issues: self.issues,
        }
    }
}

fn cut(mut text: String, max: usize) -> String {
    text.truncate(text.floor_char_boundary(max));
    text
}

/// Whether `bytes` are a JSON object with at least one key; no value is kept.
fn holds_any_key(bytes: &[u8]) -> Result<bool, serde_json::Error> {
    struct AnyKey;
    impl<'de> Visitor<'de> for AnyKey {
        type Value = bool;
        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON object")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<bool, A::Error> {
            let mut any = false;
            while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {
                any = true;
            }
            Ok(any)
        }
    }
    let mut json = serde_json::Deserializer::from_slice(bytes);
    let any = json.deserialize_map(AnyKey)?;
    json.end()?;
    Ok(any)
}
