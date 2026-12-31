//! The read-only mounts a worker's own CLI needs when it is installed outside the OS folders.

use std::collections::{HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::path::{Component, Path, PathBuf};

use super::mounts::Mount;
use super::{ContainmentError, reject_state_dir_overlap, rejects_host_secret_exposure};
use crate::exec_path::is_executable_file;
use crate::private_dirs::{exposes_home_top_level, exposes_private_dir};

const LABEL: &str = "worker CLI";
const MAX_LINKS: usize = 40;
const MAX_WRAPPER_BYTES: u64 = 16 * 1024;
const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ksh"];

/// What decides which files may be mounted for a CLI.
pub(super) struct Scope<'a> {
    /// Every other mount of the sandbox, in the order bubblewrap applies them.
    pub planned: &'a [Mount],
    pub state_dir: &'a Path,
    pub user_homes: Vec<PathBuf>,
    /// `PATH` inside the sandbox.
    pub search_path: &'a OsStr,
}

/// The mounts that make `program`, its links, its interpreter and its package visible; none when it is not installed.
pub(super) fn cli_mounts(
    scope: &Scope<'_>,
    program: &Path,
) -> Result<Vec<Mount>, ContainmentError> {
    let mut grants = Grants {
        scope,
        granted: Vec::new(),
    };
    let mut refused = None;
    let mut queue = VecDeque::new();
    for candidate in installed_as(program, scope.search_path) {
        match grants.grant(&candidate) {
            Ok(file) => {
                if let Some(earlier) = &refused {
                    tracing::warn!(
                        selected = %candidate.display(),
                        refused = %earlier,
                        "worker CLI skipped a refused PATH candidate and fell back to another"
                    );
                }
                queue.push_back((candidate, file));
                break;
            }
            Err(error) => {
                refused.get_or_insert(error);
            }
        }
    }
    if let (true, Some(error)) = (queue.is_empty(), refused) {
        return Err(error);
    }
    let mut seen = HashSet::new();
    while let Some((invoked, file)) = queue.pop_front() {
        // An agent could rewrite this file to name any other one.
        if grants.writable(&file) || !seen.insert(file.clone()) {
            continue;
        }
        for needed in script_needs(&invoked, &file, scope.search_path) {
            let granted = needed.and_then(|path| Ok((grants.grant(&path)?, path)));
            match granted {
                Ok((file, path)) => queue.push_back((path, file)),
                Err(error) => tracing::warn!(
                    script = %file.display(),
                    %error,
                    "the sandbox cannot show a file this worker CLI starts"
                ),
            }
        }
    }
    Ok(grants.granted)
}

/// The first file `program` can mean when `scope`'s planned mounts show none of them.
pub(super) fn hidden(scope: &Scope<'_>, program: &Path) -> Option<PathBuf> {
    let grants = Grants {
        scope,
        granted: Vec::new(),
    };
    let installed = installed_as(program, scope.search_path);
    let visible = |path: &PathBuf| {
        grants
            .walk(path)
            .is_ok_and(|walk| walk.links.is_empty() && grants.covering(&walk.file).is_some())
    };
    if installed.iter().any(visible) {
        return None;
    }
    installed.into_iter().next()
}

/// The executables `program` can mean: itself, or every match of a bare name on `search_path`.
fn installed_as(program: &Path, search_path: &OsStr) -> Vec<PathBuf> {
    let candidates: Vec<PathBuf> = if program.is_absolute() {
        vec![program.to_path_buf()]
    } else if program.components().count() == 1 {
        std::env::split_paths(search_path)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join(program))
            .collect()
    } else {
        Vec::new()
    };
    candidates
        .into_iter()
        .filter(|path| is_executable_file(path).is_ok())
        .collect()
}

struct Walk {
    file: PathBuf,
    /// Links on the way that no mount shows.
    links: Vec<(PathBuf, PathBuf)>,
    through_writable: bool,
}

struct Grants<'a> {
    scope: &'a Scope<'a>,
    granted: Vec<Mount>,
}

impl Grants<'_> {
    /// The bind that decides what the sandbox shows at `path`; a later one lies on top.
    fn covering(&self, path: &Path) -> Option<&Mount> {
        self.scope
            .planned
            .iter()
            .rev()
            .chain(self.granted.iter().rev())
            .find(|mount| bind_dest(mount).is_some_and(|dest| path.starts_with(dest)))
    }

    fn writable(&self, path: &Path) -> bool {
        matches!(self.covering(path), Some(Mount::Bind(_)))
    }

    fn has_link(&self, path: &Path) -> bool {
        self.scope
            .planned
            .iter()
            .chain(&self.granted)
            .any(|mount| matches!(mount, Mount::Symlink { link, .. } if link == path))
    }

    /// Resolves `path` one link at a time, the way the sandbox will.
    fn walk(&self, path: &Path) -> Result<Walk, ContainmentError> {
        let mut at = PathBuf::from("/");
        let mut pending: VecDeque<OsString> = parts(path);
        let mut links = Vec::new();
        let mut through_writable = false;
        let mut followed = 0;
        loop {
            let full = pending
                .iter()
                .fold(at.clone(), |path, part| path.join(part));
            let mounted = self
                .scope
                .planned
                .iter()
                .chain(&self.granted)
                .filter_map(bind_dest)
                .filter(|dest| **dest != at && dest.starts_with(&at) && full.starts_with(dest))
                .max_by_key(|dest| dest.components().count());
            if let Some(dest) = mounted {
                pending.drain(..dest.components().count() - at.components().count());
                at = dest.clone();
                continue;
            }
            let Some(part) = pending.pop_front() else {
                break;
            };
            if part == ".." {
                at.pop();
                continue;
            }
            let next = at.join(&part);
            if !std::fs::symlink_metadata(&next)?.is_symlink() {
                at = next;
                continue;
            }
            followed += 1;
            if followed > MAX_LINKS {
                return Err(refusal(path, "has too many links"));
            }
            let target = std::fs::read_link(&next)?;
            through_writable |= self.writable(&next);
            if self.covering(&next).is_none() && !self.has_link(&next) {
                links.push((next, target.clone()));
            }
            if target.is_absolute() {
                at = PathBuf::from("/");
            }
            for part in parts(&target).into_iter().rev() {
                pending.push_front(part);
            }
        }
        Ok(Walk {
            file: at,
            links,
            through_writable,
        })
    }

    /// Mounts what makes `path` readable inside the sandbox and returns the file behind it.
    fn grant(&mut self, path: &Path) -> Result<PathBuf, ContainmentError> {
        let Walk {
            file,
            mut links,
            through_writable,
        } = self.walk(path)?;
        if !file.is_file() {
            return Err(refusal(path, "is not a regular file"));
        }
        let root = match self.covering(&file) {
            Some(_) => None,
            None => Some(install_root(&file)),
        };
        if root.is_none() && links.is_empty() {
            return Ok(file);
        }
        if through_writable {
            let reason = "leads out of a folder the agent can write";
            return Err(refusal(path, reason));
        }
        if let Some(root) = &root {
            links.retain(|(link, _)| !link.starts_with(root));
            if inside_git_checkout(root, &self.scope.user_homes) {
                return Err(refusal(
                    root,
                    "is inside a git repository/worktree and cannot be auto-mounted",
                ));
            }
        }
        // A recreated link shows only its own name, so a link inside a subdir of home is safe,
        // but top-level home entries (e.g. `~/.claude.json`) are still refused.
        for (link, _) in &links {
            if let Some(reason) = exposes_home_top_level(link, &self.scope.user_homes) {
                return Err(refusal(link, &reason));
            }
        }
        let shown_links = links.iter().map(|(link, _)| (link, [].as_slice()));
        let shown_root = root.iter().map(|root| (root, &self.scope.user_homes[..]));
        for (shown, user_homes) in shown_links.chain(shown_root) {
            rejects_host_secret_exposure(shown, LABEL)?;
            reject_state_dir_overlap(shown, self.scope.state_dir, LABEL)?;
            if let Some(reason) = exposes_private_dir(shown, user_homes) {
                return Err(refusal(shown, &reason));
            }
        }
        self.granted.extend(
            links
                .into_iter()
                .map(|(link, target)| Mount::Symlink { target, link }),
        );
        self.granted.extend(root.map(Mount::RoBind));
        Ok(file)
    }
}

fn refusal(path: &Path, reason: &str) -> ContainmentError {
    ContainmentError::InvalidSpec(format!("{LABEL} {} {reason}", path.display()))
}

fn bind_dest(mount: &Mount) -> Option<&PathBuf> {
    match mount {
        Mount::RoBind(dest) | Mount::Bind(dest) => Some(dest),
        Mount::Symlink { .. } => None,
    }
}

fn parts(path: &Path) -> VecDeque<OsString> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_owned()),
            Component::ParentDir => Some("..".into()),
            _ => None,
        })
        .collect()
}

/// The smallest folder the CLI at `file` runs from: its npm package, the store its packages link into, or just the file.
fn install_root(file: &Path) -> PathBuf {
    let named = |dir: &Path, name: &str| dir.file_name() == Some(OsStr::new(name));
    let is_pnpm_store = |dir: &Path| {
        let version = dir.parent();
        named(dir, ".pnpm")
            || named(dir, "links")
                && version
                    .and_then(Path::parent)
                    .is_some_and(|store| named(store, "store"))
    };
    let dirs = || file.ancestors().skip(1);
    if let Some(store) = dirs().filter(|dir| is_pnpm_store(dir)).last() {
        return store.to_path_buf();
    }
    let Some(modules) = dirs().filter(|dir| named(dir, "node_modules")).last() else {
        return file.to_path_buf();
    };
    // Only `npm install --global` nests every dependency inside the package; others place them beside it.
    if !modules.parent().is_some_and(|dir| named(dir, "lib")) {
        return modules.to_path_buf();
    }
    let package = parts(file.strip_prefix(modules).unwrap_or(file));
    let scoped = package
        .front()
        .is_some_and(|name| name.to_string_lossy().starts_with('@'));
    package
        .iter()
        .take(if scoped { 2 } else { 1 })
        .fold(modules.to_path_buf(), |path, part| path.join(part))
}

/// The interpreter and, for a small shell wrapper, the files it `exec`s.
fn script_needs(
    invoked: &Path,
    file: &Path,
    search_path: &OsStr,
) -> Vec<Result<PathBuf, ContainmentError>> {
    let mut head = Vec::new();
    let read = std::fs::File::open(file)
        .and_then(|script| script.take(MAX_WRAPPER_BYTES).read_to_end(&mut head));
    if let Err(error) = read {
        return vec![Err(error.into())];
    }
    if !head.starts_with(b"#!") {
        return Vec::new();
    }
    let on_path = |name: &str| {
        installed_as(Path::new(name), search_path)
            .into_iter()
            .next()
            .ok_or_else(|| refusal(file, &format!("needs {name}, which is not on PATH")))
    };
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.lines();
    let mut shebang = lines
        .next()
        .unwrap_or_default()
        .trim_start_matches("#!")
        .split_whitespace();
    let Some(interpreter) = shebang.next().map(Path::new) else {
        return Vec::new();
    };
    let mut needs = Vec::new();
    if is_executable_file(interpreter).is_ok() {
        needs.push(Ok(interpreter.to_path_buf()));
    }
    let mut name = interpreter.file_name().and_then(OsStr::to_str);
    if name == Some("env") {
        name = shebang.find(|word| !word.starts_with('-') && !word.contains('='));
        needs.extend(name.and_then(|name| {
            match name.contains('/') {
                true => is_executable_file(Path::new(name))
                    .ok()
                    .map(|()| Ok(name.into())),
                false => Some(on_path(name)),
            }
        }));
    }
    if name.is_some_and(|name| SHELLS.contains(&name)) && (head.len() as u64) < MAX_WRAPPER_BYTES {
        let dir = invoked.parent().unwrap_or(Path::new("/"));
        for line in lines {
            needs.extend(
                exec_targets(line, dir)
                    .into_iter()
                    .filter_map(|target| match target {
                        Target::Executable(path) => {
                            is_executable_file(&path).ok().map(|()| Ok(path))
                        }
                        Target::Script(path) => (path.is_file()
                            && is_wrapper_script_path(&path, dir))
                        .then_some(Ok(path)),
                        Target::Name(name) => Some(on_path(&name)),
                    }),
            );
        }
    }
    needs
}

/// True when `path` lies inside a git checkout/worktree (stops before checking user homes or `/`).
fn inside_git_checkout(path: &Path, user_homes: &[PathBuf]) -> bool {
    let homes: Vec<PathBuf> = user_homes
        .iter()
        .flat_map(|home| [Some(home.clone()), std::fs::canonicalize(home).ok()])
        .flatten()
        .collect();
    for dir in path.ancestors() {
        if dir.parent().is_none() || homes.iter().any(|home| home == dir) {
            break;
        }
        if std::fs::symlink_metadata(dir.join(".git")).is_ok() {
            return true;
        }
    }
    false
}

/// Only scripts whose canonical path stays inside the wrapper's canonical directory (or a `node_modules`/`.pnpm` store under the wrapper's install prefix) may be mounted as a non-executable `exec` operand.
fn is_wrapper_script_path(path: &Path, basedir: &Path) -> bool {
    let (Ok(canon_path), Ok(canon_base)) =
        (std::fs::canonicalize(path), std::fs::canonicalize(basedir))
    else {
        return false;
    };
    if canon_path.starts_with(&canon_base) {
        return true;
    }
    let prefix = canon_base.parent().unwrap_or(&canon_base);
    let under_prefix = canon_path.starts_with(prefix);
    let in_js_store = canon_path
        .components()
        .any(|c| matches!(c, Component::Normal(n) if n == OsStr::new("node_modules") || n == OsStr::new(".pnpm")));
    under_prefix && in_js_store
}

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Executable(PathBuf),
    Script(PathBuf),
    Name(String),
}

/// What a wrapper's `exec <program> [<script>]` line starts; `$basedir` is how npm and pnpm wrappers name their folder.
fn exec_targets(line: &str, basedir: &Path) -> Vec<Target> {
    let words = words(line);
    let Some(exec) = words.iter().position(|word| word == "exec") else {
        return Vec::new();
    };
    if words[..exec].iter().any(|word| word.starts_with('#')) {
        return Vec::new();
    }
    words[exec + 1..]
        .iter()
        .take(2)
        .enumerate()
        .filter_map(|(index, word)| {
            let file_target = |path: PathBuf| match index {
                0 => Target::Executable(path),
                _ => Target::Script(path),
            };
            let inside = ["$basedir/", "${basedir}/"]
                .iter()
                .find_map(|prefix| word.strip_prefix(prefix));
            if let Some(rest) = inside {
                return Some(file_target(basedir.join(rest)));
            }
            if word.starts_with('/') {
                return Some(file_target(word.into()));
            }
            let plain = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+');
            let is_name = index == 0
                && word.starts_with(|c: char| c.is_ascii_alphabetic())
                && word.chars().all(plain);
            is_name.then(|| Target::Name(word.clone()))
        })
        .collect()
}

/// Splits a shell line at spaces outside quotes and drops the quotes.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    for c in line.chars() {
        match quote {
            Some(open) if c == open => quote = None,
            Some(_) => word.push(c),
            None if matches!(c, '\'' | '"') => quote = Some(c),
            None if c.is_whitespace() || c == ';' => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            None => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

#[cfg(test)]
mod tests;
