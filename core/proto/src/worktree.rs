// SPDX-License-Identifier: AGPL-3.0-only

//! Linked git worktree detection and ephemeral worktree workspace path resolution.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::Read;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use crate::onboarding::normalize_workspace_key;

const MAX_GIT_META_BYTES: usize = 8 * 1024;
const MAX_ANCESTOR_LEVELS: usize = 16;
const STANDARD_REPO_DIRS: [&str; 4] = ["projects", "code", "dev", "src"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedWorkspace {
    Canonical(String),
    UnresolvedEphemeral,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EphemeralKind { Claude, DotWorktrees, T3, Codex }

#[derive(Debug, Clone, PartialEq, Eq)]
enum DirIdentity {
    #[cfg(unix)]
    Unix(u64, u64),
    Path(String),
}

enum RepoMatch { Unique(String), None, Ambiguous }

impl RepoMatch {
    fn into_workspace(self) -> ResolvedWorkspace {
        match self {
            Self::Unique(p) => ResolvedWorkspace::Canonical(p),
            _ => ResolvedWorkspace::UnresolvedEphemeral,
        }
    }
}

fn read_bounded_regular_file(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_GIT_META_BYTES as u64 { return None; }
    let file = File::open(path).ok()?;
    if !file.metadata().ok()?.file_type().is_file() { return None; }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_GIT_META_BYTES as u64 + 1).read_to_end(&mut buf).ok()?;
    (buf.len() <= MAX_GIT_META_BYTES).then(|| String::from_utf8(buf).ok()).flatten()
}

fn lexically_resolve(base: &Path, target: &str) -> Option<PathBuf> {
    let target = crate::strip_windows_verbatim_drive(target.trim());
    if target.is_empty() || target.chars().any(char::is_control) { return None; }
    let joined = if Path::new(target).is_absolute() { PathBuf::from(target) } else { base.join(target) };
    let (mut prefix, mut has_root, mut normals) = (None::<OsString>, false, Vec::<OsString>::new());
    for comp in joined.components() {
        match comp {
            Component::Prefix(p) => prefix = Some(p.as_os_str().to_os_string()),
            Component::RootDir => has_root = true,
            Component::CurDir => {}
            Component::ParentDir => { normals.pop()?; }
            Component::Normal(seg) => normals.push(seg.to_os_string()),
        }
    }
    let mut out = has_root.then(PathBuf::new)?;
    if let Some(p) = prefix { out.push(p); }
    out.push(Component::RootDir.as_os_str());
    out.extend(normals);
    Some(out)
}

fn canonical_or_norm(path: &Path) -> String {
    fs::canonicalize(path)
        .ok()
        .and_then(|p| p.to_str().and_then(normalize_workspace_key))
        .or_else(|| path.to_str().and_then(normalize_workspace_key))
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn parse_git_file_target(dot_git: &Path, base: &Path) -> Option<PathBuf> {
    let content = read_bounded_regular_file(dot_git)?;
    lexically_resolve(base, content.lines().next()?.strip_prefix("gitdir:")?.trim())
}

fn resolve_from_git_dir(ancestor: &Path, norm_input: &str, git_dir: &Path) -> Option<String> {
    if !fs::symlink_metadata(git_dir).ok()?.file_type().is_dir() { return None; }
    let commondir = git_dir.join("commondir");
    let main_git_dir = match fs::symlink_metadata(&commondir) {
        Ok(m) if m.file_type().is_file() => lexically_resolve(git_dir, read_bounded_regular_file(&commondir)?.trim())?,
        Ok(_) => return None,
        Err(_) if git_dir.parent().and_then(Path::file_name) == Some(OsStr::new("worktrees")) => {
            git_dir.parent()?.parent()?.to_path_buf()
        }
        Err(_) => return None,
    };
    if main_git_dir.file_name() != Some(OsStr::new(".git"))
        || !fs::symlink_metadata(&main_git_dir).ok()?.file_type().is_dir()
    {
        return None;
    }
    let main_repo_root = main_git_dir.parent()?;
    if !fs::metadata(main_repo_root).ok()?.is_dir() { return None; }
    let resolved = canonical_or_norm(main_repo_root);
    let ancestor_norm = ancestor.to_str().and_then(normalize_workspace_key)?;
    let self_loop = resolved == norm_input
        || resolved == ancestor_norm
        || resolved == canonical_or_norm(ancestor)
        || resolved == canonical_or_norm(Path::new(norm_input));
    (!self_loop).then_some(resolved)
}

pub fn resolve_live_linked_worktree(path: &Path) -> Option<String> {
    let norm = path.is_absolute().then(|| path.to_str()).flatten().and_then(normalize_workspace_key)?;
    let mut current = Path::new(&norm);
    for _ in 0..=MAX_ANCESTOR_LEVELS {
        let dot_git = current.join(".git");
        if let Ok(meta) = fs::symlink_metadata(&dot_git) {
            return meta.file_type().is_file()
                .then(|| parse_git_file_target(&dot_git, current))
                .flatten()
                .and_then(|git_dir| resolve_from_git_dir(current, &norm, &git_dir));
        }
        let parent = current.parent()?;
        if parent == current { break; }
        current = parent;
    }
    None
}

pub fn is_linked_git_worktree_dir(path: &Path) -> bool {
    let Some(norm) = path.is_absolute().then(|| path.to_str()).flatten().and_then(normalize_workspace_key) else { return false };
    let dir = Path::new(&norm);
    let Some(git_dir) = parse_git_file_target(&dir.join(".git"), dir) else { return false };
    resolve_from_git_dir(dir, &norm, &git_dir).is_some()
        || git_dir.parent().and_then(Path::file_name) == Some(OsStr::new("worktrees"))
}

fn split_normalized_path(norm: &str) -> Option<(&str, char, Vec<&str>)> {
    if let Some(rest) = norm.strip_prefix('/') {
        return Some(("/", '/', rest.split('/').filter(|s| !s.is_empty()).collect()));
    }
    let b = norm.as_bytes();
    if b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'/' | b'\\') {
        return Some((&norm[..3], b[2] as char, norm[3..].split(['/', '\\']).filter(|s| !s.is_empty()).collect()));
    }
    None
}

fn is_filesystem_root(path: &str) -> bool {
    split_normalized_path(path).is_some_and(|(_, _, segs)| segs.is_empty())
}

fn parse_ephemeral_path(norm: &str) -> Option<(EphemeralKind, String, char, Vec<&str>)> {
    let (root, sep, segs) = split_normalized_path(norm)?;
    for i in 0..segs.len() {
        let (kind, after_start) = match segs[i] {
            ".claude" if segs.get(i + 1) == Some(&"worktrees") => (EphemeralKind::Claude, i + 2),
            ".t3" if segs.get(i + 1) == Some(&"worktrees") => (EphemeralKind::T3, i + 2),
            ".codex" if segs.get(i + 1) == Some(&"worktrees") => (EphemeralKind::Codex, i + 2),
            ".worktrees" => (EphemeralKind::DotWorktrees, i + 1),
            _ => continue,
        };
        if after_start < segs.len() {
            let prefix = if i == 0 { root.to_owned() } else { format!("{root}{}", segs[..i].join(&sep.to_string())) };
            return Some((kind, prefix, sep, segs[after_start..].to_vec()));
        }
    }
    None
}

pub fn is_ephemeral_worktree_path(raw: &str) -> bool {
    normalize_workspace_key(raw).as_deref().is_some_and(|norm| parse_ephemeral_path(norm).is_some())
}

fn is_likely_home_dir(path: &str, env_homes: &[String]) -> bool {
    let Some(norm) = normalize_workspace_key(path) else { return false };
    if env_homes.iter().any(|h| h == &norm) {
        return true;
    }
    let Some((root, _, segs)) = split_normalized_path(&norm) else { return false };
    segs.len() == 2
        && !segs[1].is_empty()
        && if root == "/" { matches!(segs[0], "home" | "Users") } else { segs[0].eq_ignore_ascii_case("users") }
}

fn dir_identity(norm: &str) -> DirIdentity {
    #[cfg(unix)]
    if let Ok(meta) = fs::metadata(norm)
        && meta.is_dir()
    {
        return DirIdentity::Unix(meta.dev(), meta.ino());
    }
    DirIdentity::Path(canonical_or_norm(Path::new(norm)))
}

fn find_matching_known_root(target: &str, known_roots: &[String]) -> Option<String> {
    known_roots
        .iter()
        .find(|r| r.as_str() == target)
        .or_else(|| {
            let target_id = dir_identity(target);
            known_roots.iter().find(|r| dir_identity(r) == target_id)
        })
        .cloned()
}

fn dedup_repo_matches(entries: impl IntoIterator<Item = (DirIdentity, String)>) -> RepoMatch {
    let mut seen: Vec<(DirIdentity, String)> = Vec::new();
    for (id, spelling) in entries {
        if !seen.iter().any(|(existing, _)| *existing == id) { seen.push((id, spelling)); }
    }
    match seen.len() {
        1 => RepoMatch::Unique(seen.swap_remove(0).1),
        n if n > 1 => RepoMatch::Ambiguous,
        _ => RepoMatch::None,
    }
}

fn match_repo_name(repo: &str, known_roots: &[String], home_hints: &[&str], sep: char) -> RepoMatch {
    let known_iter = known_roots.iter().filter_map(|root| {
        let base = (!is_filesystem_root(root)).then(|| root.rsplit(['/', '\\']).next().filter(|s| !s.is_empty())).flatten();
        (base == Some(repo)).then(|| (dir_identity(root), root.clone()))
    });
    if let m @ (RepoMatch::Unique(_) | RepoMatch::Ambiguous) = dedup_repo_matches(known_iter) {
        return m;
    }
    let std_iter = home_hints
        .iter()
        .copied()
        .filter(|h| !h.is_empty() && !is_filesystem_root(h))
        .flat_map(|h| STANDARD_REPO_DIRS.into_iter().map(move |d| format!("{h}{sep}{d}{sep}{repo}")))
        .chain(std::iter::once(format!("/projects/{repo}")))
        .filter_map(|raw| normalize_workspace_key(&raw))
        .filter(|cand| fs::symlink_metadata(Path::new(cand).join(".git")).is_ok_and(|m| m.file_type().is_dir()))
        .map(|cand| (dir_identity(&cand), canonical_or_norm(Path::new(&cand))));
    dedup_repo_matches(std_iter)
}

fn resolve_workspace_path_inner(raw: &str, known_roots: &[String], env_homes: &[String]) -> ResolvedWorkspace {
    let Some(norm) = normalize_workspace_key(raw) else {
        return ResolvedWorkspace::Canonical(raw.trim().to_owned());
    };
    let known: Vec<String> = known_roots.iter().filter_map(|r| normalize_workspace_key(r)).collect();
    let prefer_known = |target: &str| {
        find_matching_known_root(target, &known).unwrap_or_else(|| canonical_or_norm(Path::new(target)))
    };
    if let Some(main_root) = resolve_live_linked_worktree(Path::new(&norm)) {
        return ResolvedWorkspace::Canonical(prefer_known(&main_root));
    }
    let Some((kind, prefix, sep, after)) = parse_ephemeral_path(&norm) else {
        return ResolvedWorkspace::Canonical(norm);
    };
    let valid_prefix = !prefix.is_empty() && !is_filesystem_root(&prefix);

    match kind {
        EphemeralKind::Claude => {
            let ok = valid_prefix
                && (find_matching_known_root(&prefix, &known).is_some()
                    || (Path::new(&prefix).is_dir()
                        && (!is_likely_home_dir(&prefix, env_homes) || Path::new(&prefix).join(".git").exists())));
            if ok { ResolvedWorkspace::Canonical(prefer_known(&prefix)) } else { ResolvedWorkspace::UnresolvedEphemeral }
        }
        EphemeralKind::DotWorktrees => {
            if valid_prefix && (find_matching_known_root(&prefix, &known).is_some() || Path::new(&prefix).join(".git").exists()) {
                return ResolvedWorkspace::Canonical(prefer_known(&prefix));
            }
            if after.len() >= 2 {
                let repo = after[0];
                if valid_prefix
                    && let Some(cand) = normalize_workspace_key(&format!("{prefix}{sep}{repo}"))
                    && (find_matching_known_root(&cand, &known).is_some() || Path::new(&cand).is_dir())
                {
                    return ResolvedWorkspace::Canonical(prefer_known(&cand));
                }
                let mut hints = vec![prefix.as_str()];
                hints.extend(env_homes.iter().map(String::as_str).filter(|h| *h != prefix.as_str()));
                match_repo_name(repo, &known, &hints, sep).into_workspace()
            } else if after.len() == 1 && valid_prefix && Path::new(&prefix).is_dir() && !is_likely_home_dir(&prefix, env_homes) {
                ResolvedWorkspace::Canonical(canonical_or_norm(Path::new(&prefix)))
            } else {
                ResolvedWorkspace::UnresolvedEphemeral
            }
        }
        EphemeralKind::T3 => after
            .first()
            .map_or(ResolvedWorkspace::UnresolvedEphemeral, |repo| match_repo_name(repo, &known, &[prefix.as_str()], sep).into_workspace()),
        EphemeralKind::Codex => {
            let Some(&first) = after.first() else { return ResolvedWorkspace::UnresolvedEphemeral };
            let hints = [prefix.as_str()];
            match match_repo_name(first, &known, &hints, sep) {
                RepoMatch::Unique(m) => ResolvedWorkspace::Canonical(m),
                RepoMatch::Ambiguous => ResolvedWorkspace::UnresolvedEphemeral,
                RepoMatch::None => after
                    .get(1)
                    .map_or(ResolvedWorkspace::UnresolvedEphemeral, |second| match_repo_name(second, &known, &hints, sep).into_workspace()),
            }
        }
    }
}

pub fn resolve_workspace_path(raw: &str, known_roots: &[String]) -> ResolvedWorkspace {
    let env_homes: Vec<String> = ["HOME", "USERPROFILE"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
        .filter_map(|v| normalize_workspace_key(&v))
        .collect();
    resolve_workspace_path_inner(raw, known_roots, &env_homes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let p = std::env::temp_dir().join(format!("akort-wt-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TempDir { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.0); } }

    fn pstr(p: &Path) -> String { p.to_str().unwrap().to_owned() }

    fn write_gitfile(dir: &Path, body: &str) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(".git"), body).unwrap();
    }

    fn mk_worktree(main: &Path, wt: &Path, name: &str, with_commondir: bool, rel: bool) {
        let wt_git = main.join(".git/worktrees").join(name);
        fs::create_dir_all(&wt_git).unwrap();
        if with_commondir { fs::write(wt_git.join("commondir"), "../..\n").unwrap(); }
        let target = if rel { format!("../{}/.git/worktrees/{name}", main.file_name().unwrap().to_str().unwrap()) } else { pstr(&wt_git) };
        write_gitfile(wt, &format!("gitdir: {target}\n"));
    }

    #[test]
    fn live_worktree_resolution_subdirs_and_bounds() {
        let tmp = TempDir::new("live");
        let (main, wt_abs, wt_rel, wt_nocd) = (tmp.0.join("repo"), tmp.0.join("wt-abs"), tmp.0.join("wt-rel"), tmp.0.join("wt-nocd"));
        mk_worktree(&main, &wt_abs, "abs", true, false);
        mk_worktree(&main, &wt_rel, "rel", true, true);
        mk_worktree(&main, &wt_nocd, "nocd", false, false);

        let want = canonical_or_norm(&main);
        for wt in [&wt_abs, &wt_rel, &wt_nocd] {
            assert_eq!(resolve_live_linked_worktree(wt).as_deref(), Some(want.as_str()));
            assert!(is_linked_git_worktree_dir(wt));
        }
        assert_eq!(resolve_live_linked_worktree(&main), None);
        assert!(!is_linked_git_worktree_dir(&main));

        let deep16 = (0..16).fold(wt_abs.clone(), |p, i| p.join(format!("d{i}")));
        let deep17 = deep16.join("d16");
        fs::create_dir_all(&deep17).unwrap();
        assert_eq!(resolve_live_linked_worktree(&deep16).as_deref(), Some(want.as_str()));
        assert!(!is_linked_git_worktree_dir(&deep16));
        assert_eq!(resolve_live_linked_worktree(&deep17), None);

        for bad in ["rel/wt", "/a/../b", "/a/./b", "/a\0b"] {
            assert_eq!(resolve_live_linked_worktree(Path::new(bad)), None);
            assert!(!is_linked_git_worktree_dir(Path::new(bad)));
        }
        let (big, esc) = (tmp.0.join("wt-big"), tmp.0.join("wt-esc"));
        write_gitfile(&big, &format!("gitdir: {}\n{}", pstr(&main), "x".repeat(9000)));
        write_gitfile(&esc, "gitdir: ../../../../../../../../../../../../../../../tmp\n");
        for bad_dir in [&big, &esc] {
            assert_eq!(resolve_live_linked_worktree(bad_dir), None);
            assert!(!is_linked_git_worktree_dir(bad_dir));
        }
    }

    #[test]
    fn submodule_dangling_and_symlink_safety() {
        let tmp = TempDir::new("safety");
        let main = tmp.0.join("main");
        let (sub_git, sub_dir) = (main.join(".git/modules/sub"), main.join("sub"));
        fs::create_dir_all(&sub_git).unwrap();
        write_gitfile(&sub_dir, &format!("gitdir: {}\n", pstr(&sub_git)));
        assert_eq!(resolve_live_linked_worktree(&sub_dir), None);
        assert!(!is_linked_git_worktree_dir(&sub_dir));

        let dangling = tmp.0.join("wt-dangling");
        write_gitfile(&dangling, "gitdir: /nonexistent-akort-root/.git/worktrees/w1\n");
        assert_eq!(resolve_live_linked_worktree(&dangling), None);
        assert!(is_linked_git_worktree_dir(&dangling));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let (wt_real, wt_sym_dotgit, wt_sym_gd) = (tmp.0.join("wt-real"), tmp.0.join("wt-sym-dotgit"), tmp.0.join("wt-sym-gd"));
            mk_worktree(&main, &wt_real, "real", true, false);
            fs::create_dir_all(&wt_sym_dotgit).unwrap();
            symlink(wt_real.join(".git"), wt_sym_dotgit.join(".git")).unwrap();
            assert_eq!(resolve_live_linked_worktree(&wt_sym_dotgit), None);
            assert!(!is_linked_git_worktree_dir(&wt_sym_dotgit));

            let sym_gd = main.join(".git/worktrees/sym-gd");
            symlink(main.join(".git/worktrees/real"), &sym_gd).unwrap();
            write_gitfile(&wt_sym_gd, &format!("gitdir: {}\n", pstr(&sym_gd)));
            assert_eq!(resolve_live_linked_worktree(&wt_sym_gd), None);

            let (wt_sym_cd, cd_real) = (tmp.0.join("wt-sym-cd"), tmp.0.join("cd-file"));
            mk_worktree(&main, &wt_sym_cd, "sym-cd", false, false);
            fs::write(&cd_real, "../..\n").unwrap();
            symlink(&cd_real, main.join(".git/worktrees/sym-cd/commondir")).unwrap();
            assert_eq!(resolve_live_linked_worktree(&wt_sym_cd), None);

            let (sym_repo, real_git, wt_sym_main) = (tmp.0.join("sym-repo"), tmp.0.join("real-git"), tmp.0.join("wt-sym-main"));
            fs::create_dir_all(real_git.join("worktrees/w")).unwrap();
            fs::create_dir_all(&sym_repo).unwrap();
            symlink(&real_git, sym_repo.join(".git")).unwrap();
            write_gitfile(&wt_sym_main, &format!("gitdir: {}\n", pstr(&sym_repo.join(".git/worktrees/w"))));
            assert_eq!(resolve_live_linked_worktree(&wt_sym_main), None);
        }
    }

    #[test]
    fn ephemeral_detection_and_resolution() {
        for ok in [
            "/p/ak/.claude/worktrees/wt1", "/p/ak/.claude/worktrees/wt1/sub", "/h/.worktrees/ak/wt1",
            "/h/.t3/worktrees/ak/t3-1", "/h/.codex/worktrees/ab12/ak", r"C:\Users\dev\.t3\worktrees\ak\wt1",
        ] {
            assert!(is_ephemeral_worktree_path(ok), "expected ephemeral: {ok}");
        }
        for no in ["/p/ak/.claude/worktrees", "/h/.worktrees", "/h/.t3/worktrees/", "/p/akort", "rel/.worktrees/wt1"] {
            assert!(!is_ephemeral_worktree_path(no), "expected non-ephemeral: {no}");
        }

        let tmp = TempDir::new("ephem");
        let home = tmp.0.join("home-sim");
        let (repo_p, sibling_p, plain_dir) = (home.join("projects/demo-x"), home.join("direct-repo"), tmp.0.join("plain-ws"));
        fs::create_dir_all(repo_p.join(".git")).unwrap();
        fs::create_dir_all(&sibling_p).unwrap();
        fs::create_dir_all(&plain_dir).unwrap();
        let (env_h, repo_c, sib_c, plain_c) = (
            vec![pstr(&home)], canonical_or_norm(&repo_p), canonical_or_norm(&sibling_p), canonical_or_norm(&plain_dir),
        );
        for p in [pstr(&home), "/home/alice".into(), "/Users/alice".into(), r"C:\Users\alice".into()] {
            assert!(is_likely_home_dir(&p, &env_h));
        }
        assert!(!is_likely_home_dir("/home/alice/projects", &env_h));

        let res = |raw: &str, known: &[String]| resolve_workspace_path_inner(raw, known, &env_h);
        let (h, rp, pd) = (pstr(&home), pstr(&repo_p), pstr(&plain_dir));
        let t3_std = format!("{h}/.t3/worktrees/demo-x/t3-abc");
        let dup = vec!["/a/same-repo".to_owned(), "/b/same-repo".to_owned()];
        for (raw, known, want) in [
            (format!("{h}/.claude/worktrees/wt1"), &[][..], ResolvedWorkspace::UnresolvedEphemeral),
            (format!("{rp}/.claude/worktrees/wt1/sub"), &[], ResolvedWorkspace::Canonical(repo_c.clone())),
            (format!("{rp}/.worktrees/feat"), &[], ResolvedWorkspace::Canonical(repo_c.clone())),
            (format!("{h}/.worktrees/direct-repo/wt1"), &[], ResolvedWorkspace::Canonical(sib_c)),
            (format!("{h}/.worktrees/demo-x/wt1"), &[], ResolvedWorkspace::Canonical(repo_c.clone())),
            (format!("{pd}/.worktrees/feat"), &[], ResolvedWorkspace::Canonical(plain_c)),
            (format!("{h}/.worktrees/orphan"), &[], ResolvedWorkspace::UnresolvedEphemeral),
            (t3_std.clone(), &[], ResolvedWorkspace::Canonical(repo_c.clone())),
            (format!("{h}/.codex/worktrees/deadbeef/demo-x/src"), &[], ResolvedWorkspace::Canonical(repo_c.clone())),
            (format!("{h}/.t3/worktrees/no-such-repo-999/wt"), &[], ResolvedWorkspace::UnresolvedEphemeral),
            ("/h/.t3/worktrees/same-repo/wt1".into(), &dup, ResolvedWorkspace::UnresolvedEphemeral),
            ("/h/.codex/worktrees/same-repo/demo-x".into(), &dup, ResolvedWorkspace::UnresolvedEphemeral),
        ] {
            assert_eq!(res(&raw, known), want, "case {raw}");
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let alias = tmp.0.join("alias-dir/demo-x");
            fs::create_dir_all(alias.parent().unwrap()).unwrap();
            symlink(&repo_p, &alias).unwrap();
            assert_eq!(res(&t3_std, &[pstr(&alias), repo_c.clone()]), ResolvedWorkspace::Canonical(pstr(&alias)));
            let live_wt = tmp.0.join("live-wt-pref");
            mk_worktree(&repo_p, &live_wt, "pref", true, false);
            assert_eq!(resolve_workspace_path(&pstr(&live_wt), &[pstr(&alias)]), ResolvedWorkspace::Canonical(pstr(&alias)));
        }
        assert_eq!(resolve_workspace_path("/plain/repo/", &[]), ResolvedWorkspace::Canonical("/plain/repo".into()));
        assert_eq!(resolve_workspace_path("  rel/path  ", &[]), ResolvedWorkspace::Canonical("rel/path".into()));
    }
}
