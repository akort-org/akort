//! A repository's full forge identity, so same-named repositories never stand in for each other.

use crate::v1;

/// Host and `owner/name`, lowercased because forges compare both without case.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ForgeRepo {
    host: String,
    path: String,
}

impl ForgeRepo {
    fn new(host: &str, path: &str) -> Option<Self> {
        let path = path.trim_matches('/');
        let path = path.strip_suffix(".git").unwrap_or(path);
        let full = path.contains('/') && path.split('/').all(|part| !part.is_empty());
        (full && !host.is_empty()).then(|| Self {
            host: host.to_ascii_lowercase(),
            path: path.to_ascii_lowercase(),
        })
    }

    /// Reads an https, ssh or `git@host:owner/name` remote; a local folder has no forge identity.
    pub(super) fn from_remote(remote: &str) -> Option<Self> {
        let remote = remote.trim();
        let Some((scheme, rest)) = remote.split_once("://") else {
            let (user_host, path) = remote.split_once(':')?;
            let (_, host) = user_host.split_once('@')?;
            return Self::new(host, path);
        };
        let (authority, path) = rest.split_once('/')?;
        let host = authority.rsplit('@').next()?;
        let default_port = match scheme {
            "https" => ":443",
            "ssh" => ":22",
            _ => return None,
        };
        Self::new(host.strip_suffix(default_port).unwrap_or(host), path)
    }

    pub(super) fn from_pr(pr: &v1::PullRequest) -> Option<Self> {
        let host = match pr.forge_key.as_str() {
            "github" => "github.com",
            _ => return None,
        };
        Self::new(host, &pr.repo_id)
    }
}

#[cfg(test)]
mod tests {
    use super::ForgeRepo;

    #[test]
    fn remote_spellings_of_one_repository_are_equal() {
        let expected = ForgeRepo::new("github.com", "org/app");
        assert!(expected.is_some());
        for remote in [
            "https://github.com/org/app",
            "https://token@GitHub.com:443/Org/App.git/",
            "ssh://git@github.com:22/org/app.git",
            "git@github.com:org/app.git",
        ] {
            assert_eq!(ForgeRepo::from_remote(remote), expected, "{remote}");
        }
        assert_ne!(
            ForgeRepo::from_remote("git@gitlab.com:org/app.git"),
            expected
        );
        for unknown in [
            "/src/org/app",
            "app",
            "https://github.com/app",
            "file:///org/app",
        ] {
            assert_eq!(ForgeRepo::from_remote(unknown), None, "{unknown}");
        }
    }
}
