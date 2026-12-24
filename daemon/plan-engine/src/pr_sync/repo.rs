// SPDX-License-Identifier: AGPL-3.0-only
//! Maps a PR's `repo_id` to GitHub `owner/name` via the bound project repo's git config, without running git.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

const MAX_CONFIG_BYTES: u64 = 256 * 1024;

/// One `owner/name` slug segment pair as the GitHub REST API accepts it.
#[doc(hidden)]
pub fn valid_repo(repo: &str) -> bool {
    let segment_ok = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    let mut parts = repo.split('/');
    matches!(
        (parts.next(), parts.next(), parts.next()),
        (Some(owner), Some(name), None) if segment_ok(owner) && segment_ok(name)
    )
}

/// `owner/name` of an https, ssh, git or scp-style (`git@github.com:o/n`) remote on exactly `github.com`.
pub fn github_slug(url: &str) -> Option<String> {
    let url = url.trim();
    let (host, path) = match url.split_once("://") {
        Some((scheme, rest)) => {
            if !matches!(
                scheme.to_ascii_lowercase().as_str(),
                "https" | "http" | "ssh" | "git" | "git+ssh"
            ) {
                return None;
            }
            let (authority, path) = rest.split_once('/')?;
            let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            let host = host.split_once(':').map_or(host, |(h, _)| h);
            (host, path)
        }
        None => {
            let (authority, path) = url.split_once(':')?;
            let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
            (host, path)
        }
    };
    if !host.eq_ignore_ascii_case("github.com") {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    valid_repo(path).then(|| path.to_owned())
}

/// The remote a `[remote "name"]` or legacy `[remote.name]` header opens; section names are case-insensitive, subsections are not.
fn remote_section(header: &str) -> Option<String> {
    let inner = header.strip_prefix('[')?.split_once(']')?.0.trim();
    let (section, subsection) = match inner.split_once(char::is_whitespace) {
        Some((section, rest)) => {
            let rest = rest.trim();
            let quoted = rest.strip_prefix('"')?.strip_suffix('"')?;
            (
                section,
                Some(quoted.replace("\\\"", "\"").replace("\\\\", "\\")),
            )
        }
        None => match inner.split_once('.') {
            Some((section, name)) => (section, Some(name.to_ascii_lowercase())),
            None => (inner, None),
        },
    };
    subsection.filter(|_| section.eq_ignore_ascii_case("remote"))
}

/// A config value with surrounding quotes, escapes and trailing `#`/`;` comments removed.
fn config_value(raw: &str) -> String {
    let mut out = String::new();
    let (mut quoted, mut chars) = (false, raw.trim().chars());
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' => out.extend(chars.next()),
            '#' | ';' if !quoted => break,
            c => out.push(c),
        }
    }
    out.trim().to_owned()
}

/// `(remote, url)` pairs from a git config file's text.
fn remotes(config: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut current: Option<String> = None;
    for line in config.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            current = remote_section(line);
            continue;
        }
        let Some(name) = &current else { continue };
        if let Some((key, value)) = line.split_once('=')
            && key.trim().eq_ignore_ascii_case("url")
        {
            out.push((name.clone(), config_value(value)));
        }
    }
    out
}

/// Opens without blocking on a FIFO or device, and reads at most [`MAX_CONFIG_BYTES`] of a regular file.
fn read_bounded(path: &Path) -> Option<String> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32);
    }
    let file = options.open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(MAX_CONFIG_BYTES).read_to_string(&mut text).ok()?;
    Some(text)
}

/// The one GitHub slug `repo_root` is bound to: a remote named `repo_id` decides alone; otherwise the remotes whose repository is named `repo_id`, else all of them, must agree on one repository.
#[doc(hidden)]
pub fn remote_slug(repo_root: &Path, repo_id: &str) -> Option<String> {
    let git_dir = crate::mesh::bundle::resolve_git_dir(repo_root).ok()?;
    let common = read_bounded(&git_dir.join("commondir"))
        .map_or_else(|| git_dir.clone(), |dir| git_dir.join(dir.trim()));
    let config = read_bounded(&common.join("config"))?;
    let all = remotes(&config);
    let explicit: Vec<&String> = all
        .iter()
        .filter(|(name, _)| name == repo_id)
        .map(|(_, url)| url)
        .collect();
    let github: Vec<(String, String)> = if explicit.is_empty() {
        all.iter()
            .filter_map(|(name, url)| github_slug(url).map(|slug| (name.clone(), slug)))
            .collect()
    } else {
        let slugs: Option<Vec<(String, String)>> = explicit
            .iter()
            .map(|url| github_slug(url).map(|slug| (repo_id.to_owned(), slug)))
            .collect();
        let Some(slugs) = slugs else {
            tracing::debug!("the remote named for this repo is not on GitHub; PR sync skips it");
            return None;
        };
        slugs
    };
    let named = |(_, slug): &&(String, String)| {
        slug.rsplit('/')
            .next()
            .is_some_and(|repo| repo.eq_ignore_ascii_case(repo_id))
    };
    let mut candidates = distinct(github.iter().filter(named));
    if candidates.is_empty() {
        candidates = distinct(github.iter());
    }
    if candidates.len() > 1 {
        tracing::debug!(
            candidates = candidates.len(),
            "ambiguous GitHub remotes; PR sync skips this repo"
        );
        return None;
    }
    candidates.into_values().next().cloned()
}

/// Remotes' slugs keyed case-insensitively, as GitHub resolves repository names.
fn distinct<'a>(
    remotes: impl Iterator<Item = &'a (String, String)>,
) -> BTreeMap<String, &'a String> {
    remotes
        .map(|(_, slug)| (slug.to_ascii_lowercase(), slug))
        .collect()
}
