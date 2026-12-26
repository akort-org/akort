//! Whether the akortd behind this window's endpoint serves our own state directory.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};

use akort_client::BackendMode;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Ownership {
    /// Nothing answered at the endpoint yet, so nobody else can be serving it.
    Untouched,
    /// Something we did not start answered, and nothing says yet whose it is.
    Unknown,
    Ours,
    /// Ours until its stream ended; whatever answers next may be another one.
    Lost,
    Foreign,
}

impl Ownership {
    const ALL: [Self; 5] = [
        Self::Untouched,
        Self::Unknown,
        Self::Ours,
        Self::Lost,
        Self::Foreign,
    ];

    /// Whether an akortd for our state directory may take the place of one that is gone.
    pub fn may_start(self) -> bool {
        matches!(self, Self::Untouched | Self::Ours | Self::Lost)
    }
}

#[derive(Debug)]
pub struct Owner {
    state_dir: PathBuf,
    /// Settled by the endpoint alone: a socket in our state directory can only be ours, one elsewhere never is.
    by_endpoint: bool,
    state: AtomicU8,
}

impl Owner {
    pub fn new(state_dir: &Path, mode: &BackendMode) -> Self {
        let settled = match mode {
            BackendMode::Unix { path } => Some(socket_is_in(path, state_dir)),
            _ => None,
        };
        let state = match settled {
            None => Ownership::Untouched,
            Some(true) => Ownership::Ours,
            Some(false) => {
                warn_foreign(state_dir, &path_of(mode));
                Ownership::Foreign
            }
        };
        Self {
            state_dir: state_dir.to_path_buf(),
            by_endpoint: settled.is_some(),
            state: AtomicU8::new(state as u8),
        }
    }

    pub fn get(&self) -> Ownership {
        Ownership::ALL[usize::from(self.state.load(Ordering::Acquire))]
    }

    fn change(&self, from: &[Ownership], to: Ownership) {
        for from in from {
            let (from, to) = (*from as u8, to as u8);
            let order = (Ordering::AcqRel, Ordering::Acquire);
            if self
                .state
                .compare_exchange(from, to, order.0, order.1)
                .is_ok()
            {
                return;
            }
        }
    }

    /// akortd answered; `own_child` when the one we started is still running.
    pub fn answered(&self, own_child: bool) {
        use Ownership::{Lost, Ours, Unknown, Untouched};
        self.change(&[Untouched, Lost], if own_child { Ours } else { Unknown });
    }

    pub fn stream_ended(&self) {
        if !self.by_endpoint {
            self.change(&[Ownership::Ours], Ownership::Lost);
        }
    }

    /// An akortd too old to name its state directory is supervised as it always was.
    pub fn too_old_to_say(&self) {
        use Ownership::{Lost, Ours, Unknown, Untouched};
        self.change(&[Untouched, Unknown, Lost], Ours);
    }

    /// Takes the state directory akortd reports; an empty one says nothing.
    pub fn reported(&self, reported: &str) {
        if reported.is_empty() {
            return;
        }
        let own = is_own_state_dir(&self.state_dir, reported);
        // Its akortd may name our directory, but ours would not listen at this endpoint.
        if own && self.by_endpoint {
            return;
        }
        let next = if own {
            Ownership::Ours
        } else {
            Ownership::Foreign
        };
        let before = self.state.swap(next as u8, Ordering::AcqRel);
        if next == Ownership::Foreign && before != next as u8 {
            warn_foreign(&self.state_dir, reported);
        }
    }
}

fn path_of(mode: &BackendMode) -> String {
    match mode {
        BackendMode::Unix { path } => path.display().to_string(),
        other => format!("{other:?}"),
    }
}

fn warn_foreign(own: &Path, akortd: &str) {
    tracing::warn!(
        code = "desktop_state_dir_mismatch",
        own = %own.display(),
        akortd,
        "this window uses the akortd of another state directory; its background setting stays locked"
    );
}

fn warn_unresolved(path: &Path, error: &std::io::Error) {
    tracing::warn!(
        code = "desktop_state_dir_unresolved",
        path = %path.display(),
        %error,
        "cannot resolve this path, so akortd counts as the one of another state directory"
    );
}

fn socket_is_in(socket: &Path, state_dir: &Path) -> bool {
    match (resolve(socket), resolve(state_dir)) {
        (Ok(socket), Ok(state_dir)) => socket.parent() == Some(state_dir.as_path()),
        (socket_result, state_result) => {
            for (path, result) in [(socket, socket_result), (state_dir, state_result)] {
                if let Err(error) = result {
                    warn_unresolved(path, &error);
                }
            }
            false
        }
    }
}

/// The canonical path, also of one that does not exist yet: its deepest existing parent is resolved.
fn resolve(path: &Path) -> std::io::Result<PathBuf> {
    let path = std::path::absolute(path)?;
    match std::fs::canonicalize(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => {
            match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) => Ok(resolve(parent)?.join(name)),
                _ => Err(error),
            }
        }
        resolved => resolved,
    }
}

fn is_own_state_dir(own: &Path, reported: &str) -> bool {
    match std::fs::canonicalize(own) {
        Ok(own) => {
            own.to_string_lossy() == reported
                || std::fs::canonicalize(reported).is_ok_and(|other| other == own)
        }
        Err(error) => {
            warn_unresolved(own, &error);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handoff::tests::TempDir;

    fn pipe() -> BackendMode {
        BackendMode::NamedPipe {
            name: r"\\.\pipe\akortd-S-1".into(),
        }
    }

    fn name(dir: &TempDir) -> String {
        let path = std::fs::canonicalize(dir.path()).unwrap();
        path.display().to_string()
    }

    #[cfg(unix)]
    #[test]
    fn a_socket_settles_it_before_anything_is_asked() {
        use std::os::unix::fs::symlink;

        let (dir, other) = (TempDir::new("own"), TempDir::new("other"));
        let link = other.path().join("link");
        symlink(dir.path(), &link).unwrap();
        let at = |state: &Path, socket: &Path| {
            let path = socket.join("akortd.sock");
            Owner::new(state, &BackendMode::Unix { path })
        };
        let new = dir.path().join("not/made/yet");
        for (state, socket) in [
            (dir.path(), dir.path()),
            (dir.path(), &link),
            (&link, dir.path()),
            (&new, &link.join("not/made/yet")),
        ] {
            let owner = at(state, socket);
            assert_eq!(owner.get(), Ownership::Ours, "{state:?} {socket:?}");
            owner.stream_ended();
            owner.answered(false);
            owner.reported("");
            if state.exists() {
                owner.reported(&name(&dir));
            }
            assert_eq!(owner.get(), Ownership::Ours, "for good");
        }
        let elsewhere = at(dir.path(), other.path());
        elsewhere.answered(true);
        elsewhere.too_old_to_say();
        elsewhere.reported(&name(&dir));
        assert_eq!(elsewhere.get(), Ownership::Foreign);
        assert_eq!(at(&new, dir.path()).get(), Ownership::Foreign);

        symlink(
            other.path().join("akortd.sock"),
            dir.path().join("akortd.sock"),
        )
        .unwrap();
        std::fs::write(other.path().join("akortd.sock"), "").unwrap();
        let through_link = at(dir.path(), dir.path());
        assert_eq!(through_link.get(), Ownership::Foreign, "the socket itself");
    }

    #[test]
    fn a_pipe_is_settled_by_its_child_or_by_what_akortd_reports() {
        let (dir, other) = (TempDir::new("own"), TempDir::new("other"));
        let owner = || Owner::new(dir.path(), &pipe());
        assert!(owner().get().may_start(), "nothing answered yet");

        let started = owner();
        started.answered(true);
        assert_eq!(started.get(), Ownership::Ours);

        let found = owner();
        found.answered(false);
        found.reported("");
        assert_eq!(found.get(), Ownership::Unknown);
        assert!(!found.get().may_start());
        found.reported(&name(&other));
        found.reported("");
        found.answered(false);
        found.too_old_to_say();
        found.stream_ended();
        assert_eq!(
            found.get(),
            Ownership::Foreign,
            "known mismatches stay known"
        );
        found.reported(&dir.path().join(".").display().to_string());
        assert_eq!(found.get(), Ownership::Ours);

        found.answered(false);
        assert_eq!(
            found.get(),
            Ownership::Ours,
            "the same akortd still answers"
        );
        found.stream_ended();
        assert!(found.get().may_start(), "ours is gone");
        found.answered(false);
        assert_eq!(found.get(), Ownership::Unknown, "whoever came next");
        found.too_old_to_say();
        assert_eq!(found.get(), Ownership::Ours);
    }

    #[test]
    fn an_unresolvable_own_state_dir_is_never_the_reported_one() {
        let dir = TempDir::new("own");
        let owner = Owner::new(&dir.path().join("missing"), &pipe());
        owner.reported(&name(&dir));
        assert_eq!(owner.get(), Ownership::Foreign);
    }
}
