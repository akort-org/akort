//! Finds the Antigravity CLI anew for every launch, because the tool that installs it replaces its folder.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use akort_daemon_containment::exec_path::is_executable_file;
use akort_daemon_routing::routing::login_store::{FolderRule, Refused, open_dir_below};
use akort_providers::provider::ProviderUnavailable;

use crate::host_files::current_uid;

const COMMANDS: [&str; 2] = ["antigravity", "agy"];
const T3_TOOL: [&str; 3] = [".t3", "tools", "antigravity-acp"];
const T3_VERSIONS: &str = "versions";
const T3_BINARY: &str = "antigravity";
const MAX_VERSIONS: usize = 64;

/// Where to look; everything is passed in, so nothing here reads the environment.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BinaryLookup {
    /// `--adapter-bin`: a path or the name of a command on `search_path`.
    pub explicit: Option<PathBuf>,
    pub search_path: Option<OsString>,
    pub user_home: Option<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Explicit,
    SearchPath,
    T3Tools,
}

#[derive(Debug)]
struct Found {
    path: PathBuf,
    source: Source,
    /// Entries of the T3 folder that were passed over, each with its reason.
    skipped: Vec<String>,
}

/// The binary to launch now; anything but the explicit one is logged.
pub(crate) fn resolve_binary(lookup: &BinaryLookup) -> Result<PathBuf, ProviderUnavailable> {
    let found = find_binary(lookup)?;
    if found.source != Source::Explicit {
        tracing::warn!(
            code = "antigravity_binary_source",
            source = ?found.source,
            path = %found.path.display(),
            skipped = ?found.skipped,
            "no --adapter-bin was given, so the Antigravity CLI was searched for"
        );
    }
    Ok(found.path)
}

/// The same search without a log line, for asking whether there is a usable binary at all.
pub(crate) fn find_available(lookup: &BinaryLookup) -> Result<PathBuf, ProviderUnavailable> {
    find_binary(lookup).map(|found| found.path)
}

fn find_binary(lookup: &BinaryLookup) -> Result<Found, ProviderUnavailable> {
    let found = |path, source, skipped| Found {
        path,
        source,
        skipped,
    };
    if let Some(explicit) = &lookup.explicit {
        return explicit_binary(explicit, lookup)
            .map(|path| found(path, Source::Explicit, Vec::new()));
    }
    if let Some(path) = COMMANDS
        .iter()
        .find_map(|name| on_search_path(lookup, Path::new(name)))
    {
        return Ok(found(path, Source::SearchPath, Vec::new()));
    }
    let T3Search { newest, skipped } = match &lookup.user_home {
        Some(home) => search_t3(home, current_uid()),
        None => T3Search::default(),
    };
    match newest {
        Some(path) => Ok(found(path, Source::T3Tools, skipped)),
        None => Err(not_found(&skipped)),
    }
}

fn not_found(skipped: &[String]) -> ProviderUnavailable {
    let mut text = format!(
        "No Antigravity CLI found. Looked for `antigravity` and `agy` on PATH and in ~/{}/{}/{T3_VERSIONS}. Install it, or start akortd with --adapter-bin antigravity=<path>.",
        T3_TOOL.join("/"),
        os_arch(),
    );
    if !skipped.is_empty() {
        text.push_str(&format!(" Not used: {}.", skipped.join("; ")));
    }
    ProviderUnavailable(text)
}

fn explicit_binary(explicit: &Path, lookup: &BinaryLookup) -> Result<PathBuf, ProviderUnavailable> {
    if explicit.as_os_str().is_empty() {
        return Err(ProviderUnavailable(
            "--adapter-bin antigravity= names no file. Give it a path, or leave it out to search for the Antigravity CLI.".into(),
        ));
    }
    let mut parts = explicit.components();
    let bare_name = matches!(
        (parts.next(), parts.next()),
        (Some(Component::Normal(_)), None)
    );
    let usable = if bare_name {
        on_search_path(lookup, explicit)
            .ok_or_else(|| format!("no executable \"{}\" is on PATH", explicit.display()))
    } else {
        std::path::absolute(explicit)
            .map_err(|error| format!("it is not a usable path: {error}"))
            .and_then(|path| check_runnable(&path).map(|()| path))
    };
    usable.map_err(|problem| {
        ProviderUnavailable(format!(
            "--adapter-bin antigravity={} cannot be used: {problem}. Correct it, or leave it out to search for the Antigravity CLI.",
            explicit.display()
        ))
    })
}

/// Empty and relative entries would name a file below some working folder, so they are skipped.
fn on_search_path(lookup: &BinaryLookup, name: &Path) -> Option<PathBuf> {
    std::env::split_paths(lookup.search_path.as_ref()?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|path| check_runnable(path).is_ok())
}

/// Also asks whether this user may run it, which the shared check does not.
fn check_runnable(path: &Path) -> Result<(), String> {
    is_executable_file(path)?;
    #[cfg(unix)]
    rustix::fs::access(path, rustix::fs::Access::EXEC_OK)
        .map_err(|_| format!("{} may not be run by this user", path.display()))?;
    Ok(())
}

/// The name T3 gives this platform's folder.
fn os_arch() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{os}-{arch}")
}

#[derive(Debug, Default)]
struct T3Search {
    newest: Option<PathBuf>,
    skipped: Vec<String>,
}

/// The newest version T3 installed that nobody but `uid` can have changed.
fn search_t3(user_home: &Path, uid: u32) -> T3Search {
    let mut search = T3Search::default();
    let at = |dir: &Path, refused: Refused| format!("{}: {refused}", dir.display());
    let platform = os_arch();
    let [t3, tools, name] = T3_TOOL;
    let below = [t3, tools, name, platform.as_str(), T3_VERSIONS];
    let versions = match open_dir_below(user_home, &below, uid, FolderRule::ClosedToOthers) {
        Ok(Some(versions)) => versions,
        Ok(None) => return search,
        Err(refused) => {
            search
                .skipped
                .push(refused_on_the_way(user_home, &below, &refused));
            return search;
        }
    };
    let children = match versions.children(MAX_VERSIONS) {
        Ok(children) => children,
        Err(refused) => {
            search.skipped.push(refused.to_string());
            return search;
        }
    };
    if !children.complete {
        search.skipped.push(format!(
            "{}: holds more than {MAX_VERSIONS} entries, so a newer version may have been missed",
            versions.path().display()
        ));
    }
    let mut usable = Vec::new();
    for version in children.names {
        let version = Path::new(&version);
        let shown = versions.path().join(version);
        let opened = versions.open_child(version).and_then(|dir| match dir {
            Some(dir) => dir.open_file(Path::new(T3_BINARY)),
            None => Ok(None),
        });
        let checked = match opened {
            Ok(Some(file)) => file.metadata(),
            Ok(None) => continue,
            Err(refused) => {
                search.skipped.push(at(&shown, refused));
                continue;
            }
        };
        let path = shown.join(T3_BINARY);
        match checked.and_then(|meta| Ok((owner_may_run(&meta), meta.modified()?))) {
            Ok((true, modified)) => usable.push((modified, path)),
            Ok((false, _)) => search
                .skipped
                .push(format!("{}: is not executable", path.display())),
            Err(error) => search.skipped.push(format!(
                "{}: cannot be read: {}",
                path.display(),
                error.kind()
            )),
        }
    }
    search.newest = usable.into_iter().max().map(|(_, path)| path);
    search
}

/// Names the one folder that was refused; a refusal of `base` already carries its whole path.
fn refused_on_the_way(base: &Path, below: &[&str], refused: &Refused) -> String {
    match below.iter().position(|name| *name == refused.name) {
        Some(at) => {
            let path = base.join(below[..=at].iter().collect::<PathBuf>());
            format!("{} {}", path.display(), refused.problem)
        }
        None => refused.to_string(),
    }
}

fn owner_may_run(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    return std::os::unix::fs::MetadataExt::mode(meta) & 0o100 != 0;
    #[cfg(not(unix))]
    meta.is_file()
}

#[cfg(all(test, unix))]
#[path = "binary_tests.rs"]
mod tests;
