//! A made-up home folder with CLI logins.

use std::path::{Path, PathBuf};

use super::UUID;

/// A home folder with only what a test puts in it.
pub struct Home(PathBuf);

impl Home {
    pub fn empty() -> Self {
        let name = format!("akort-setup-{}", uuid::Uuid::now_v7());
        let path = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    pub fn with_two_logins() -> Self {
        let home = Self::empty();
        home.sign_in_claude();
        home.put(
            ".codex/auth.json",
            r#"{"tokens":{"id_token":"i","access_token":"a","refresh_token":"r"}}"#,
        );
        home
    }

    pub fn sign_in_claude(&self) {
        let login = format!(r#"{{"claudeAiOauth":{{"refreshToken":"r","accountUuid":"{UUID}"}}}}"#);
        self.put(".claude/.credentials.json", &login);
    }

    pub fn put(&self, file: &str, body: &str) {
        let path = self.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
