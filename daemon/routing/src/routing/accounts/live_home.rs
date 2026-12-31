use super::*;

/// Resolves every symlink in `path` (at most 40 hops), keeping a missing tail lexically, so a dangling link still names its target.
/// The deepest existing ancestor is spelled as `std::fs::canonicalize` spells it (Windows: `\\?\C:\...`), so the result compares
/// equal to, and `starts_with`, other canonical paths whichever spelling `path` used.
pub(crate) fn resolve_path_with_dangling(path: &Path) -> Option<PathBuf> {
    canonical_with_missing_tail(&resolve_links_lexically(path)?)
}

/// `std::fs::canonicalize` of `path`'s deepest existing ancestor with the missing remainder appended unchanged.
fn canonical_with_missing_tail(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        match std::fs::canonicalize(existing) {
            Ok(mut canonical) => {
                canonical.extend(missing.iter().rev());
                return Some(canonical);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing.push(existing.file_name()?);
                existing = existing.parent()?;
            }
            Err(_) => return None,
        }
    }
}

/// Windows paths name the same file whatever their letter case, so path checks there ignore it.
pub(in crate::routing) const CASE_INSENSITIVE_PATHS: bool = cfg!(windows);

/// Whether two path components name the same entry; with `case_insensitive`, `C:`/`\\?\c:` and `UNC`/`\\?\UNC` prefixes
/// match by drive or share, and names match ignoring case.
fn components_match(a: Component<'_>, b: Component<'_>, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return a == b;
    }
    match (a, b) {
        (Component::Prefix(a), Component::Prefix(b)) => {
            use std::path::Prefix::{Disk, UNC, VerbatimDisk, VerbatimUNC};
            match (a.kind(), b.kind()) {
                (Disk(a) | VerbatimDisk(a), Disk(b) | VerbatimDisk(b)) => {
                    a.eq_ignore_ascii_case(&b)
                }
                (
                    UNC(server_a, share_a) | VerbatimUNC(server_a, share_a),
                    UNC(server_b, share_b) | VerbatimUNC(server_b, share_b),
                ) => names_match(server_a, server_b) && names_match(share_a, share_b),
                _ => names_match(a.as_os_str(), b.as_os_str()),
            }
        }
        (Component::Normal(a), Component::Normal(b)) => names_match(a, b),
        (a, b) => a == b,
    }
}

/// Win32 name equality: trailing `.`/` ` are dropped and chars compare by NTFS-style single-char uppercase.
fn names_match(a: &OsStr, b: &OsStr) -> bool {
    fn folded(name: &str) -> impl Iterator<Item = char> + '_ {
        name.trim_end_matches(['.', ' ']).chars().map(|ch| {
            let mut upper = ch.to_uppercase();
            match (upper.next(), upper.next()) {
                (Some(single), None) => single,
                _ => ch,
            }
        })
    }
    match (a.to_str(), b.to_str()) {
        (Some(a), Some(b)) => folded(a).eq(folded(b)),
        _ => a == b,
    }
}

/// Whether one path equals or contains the other, compared component by component.
pub(in crate::routing) fn paths_nest(a: &Path, b: &Path, case_insensitive: bool) -> bool {
    strip_base_with_case(a, b, case_insensitive).is_some()
        || strip_base_with_case(b, a, case_insensitive).is_some()
}

/// `path`'s components after `base`, when `path` starts with every component of `base`.
fn strip_base_with_case<'a>(
    path: &'a Path,
    base: &Path,
    case_insensitive: bool,
) -> Option<Vec<Component<'a>>> {
    let mut rest = path.components();
    for expected in base.components() {
        if !components_match(rest.next()?, expected, case_insensitive) {
            return None;
        }
    }
    Some(rest.collect())
}

/// Whether two resolved paths name the same location.
pub(super) fn paths_match_with_case(a: &Path, b: &Path, case_insensitive: bool) -> bool {
    strip_base_with_case(a, b, case_insensitive).is_some_and(|rest| rest.is_empty())
}

/// F646: whether resolved `path` is `$STATE_DIR/accounts` or sits under it; on Windows ([`CASE_INSENSITIVE_PATHS`]) a
/// missing tail spelled `ACCOUNTS` is still a managed home.
pub(super) fn is_under_managed_accounts_with_case(
    path: &Path,
    canonical_state: &Path,
    case_insensitive: bool,
) -> bool {
    match strip_base_with_case(path, canonical_state, case_insensitive).as_deref() {
        Some([first, ..]) => components_match(
            *first,
            Component::Normal(OsStr::new("accounts")),
            case_insensitive,
        ),
        _ => false,
    }
}

fn resolve_links_lexically(path: &Path) -> Option<PathBuf> {
    const MAX_HOPS: usize = 40;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    fn push_reversed(pending: &mut Vec<std::ffi::OsString>, target: &Path) {
        let parts: Vec<_> = target
            .components()
            .filter_map(|component| match component {
                Component::Normal(name) => Some(name.to_os_string()),
                Component::ParentDir => Some("..".into()),
                _ => None,
            })
            .collect();
        pending.extend(parts.into_iter().rev());
    }
    fn root_of(path: &Path) -> PathBuf {
        path.components()
            .take_while(|component| matches!(component, Component::Prefix(_) | Component::RootDir))
            .collect()
    }
    let mut pending = Vec::new();
    push_reversed(&mut pending, &absolute);
    let mut resolved = root_of(&absolute);
    let mut hops = 0;
    let mut missing = false;
    while let Some(part) = pending.pop() {
        if part == ".." {
            resolved.pop();
            continue;
        }
        let candidate = resolved.join(&part);
        if missing {
            resolved = candidate;
            continue;
        }
        match std::fs::symlink_metadata(&candidate) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > MAX_HOPS {
                    return None;
                }
                let target = std::fs::read_link(&candidate).ok()?;
                if target.is_absolute() {
                    resolved = root_of(&target);
                } else if target.has_root() {
                    // Windows `\dir` targets are rooted on the link's own volume.
                    resolved = root_of(&resolved);
                }
                push_reversed(&mut pending, &target);
            }
            Ok(_) => resolved = candidate,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                missing = true;
                resolved = candidate;
            }
            Err(_) => return None,
        }
    }
    Some(resolved)
}

/// `path`'s `(st_dev, st_ino)` (Windows: volume serial and file index), following symlinks like `std::fs::metadata`.
#[cfg(unix)]
pub(super) fn file_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    let meta = std::fs::metadata(path)?;
    Ok((meta.dev(), meta.ino()))
}

/// `path`'s `(st_dev, st_ino)` (Windows: volume serial and file index), following symlinks like `std::fs::metadata`.
#[cfg(windows)]
pub(super) fn file_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;
    let info = winapi_util::file::information(&file)?;
    let (serial, index) = (info.volume_serial_number(), info.file_index());
    if !is_unique_file_id(serial, index) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "file identity unavailable on this filesystem",
        ));
    }
    Ok((serial, index))
}

#[cfg(not(any(unix, windows)))]
pub(super) fn file_identity(_path: &Path) -> std::io::Result<(u64, u64)> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "file identity unavailable on this platform",
    ))
}

/// `$HOME`, falling back to `%USERPROFILE%` on Windows.
#[doc(hidden)]
pub fn env_user_home() -> Option<PathBuf> {
    let home = std::env::var_os("HOME");
    #[cfg(windows)]
    let home = home.or_else(|| std::env::var_os("USERPROFILE"));
    home.map(PathBuf::from)
}

/// `path`'s [`file_identity`], or `None` when nothing is there; any other failure (including an identity the filesystem
/// cannot provide) is an error, so callers fail closed instead of reading it as "no overlap".
pub(super) fn identity_if_present(path: &Path) -> std::io::Result<Option<(u64, u64)>> {
    match file_identity(path) {
        Ok(id) => Ok(Some(id)),
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// The [`file_identity`] of `path` and every existing ancestor.
pub(super) fn ancestor_identities(path: &Path) -> std::io::Result<Vec<(u64, u64)>> {
    path.ancestors()
        .filter_map(|level| identity_if_present(level).transpose())
        .collect()
}

/// F334: whether the live CLI home `live`, freshly resolved, equals, contains or sits inside `home`, by path or by inode;
/// an identity that cannot be read counts as an overlap.
/// `home_ancestry` holds the identities of `home`'s levels; `home_id` is `home`'s own when it exists.
pub(super) fn overlaps_live(
    home: &Path,
    home_ancestry: &[(u64, u64)],
    home_id: Option<(u64, u64)>,
    live: &Path,
    case_insensitive: bool,
) -> bool {
    let resolved: Vec<PathBuf> = [live.canonicalize().ok(), resolve_path_with_dangling(live)]
        .into_iter()
        .flatten()
        .collect();
    if resolved
        .iter()
        .any(|live| paths_nest(home, live, case_insensitive))
    {
        return true;
    }
    match identity_if_present(live) {
        Ok(Some(live_id)) if home_ancestry.contains(&live_id) => return true,
        Ok(_) => {}
        Err(_) => return true,
    }
    home_id.is_some_and(|home_id| {
        resolved.iter().any(|live| {
            ancestor_identities(live).map_or(true, |identities| identities.contains(&home_id))
        })
    })
}

/// Launch-time recheck: an isolated CLI home is never a symlink and never equals, contains or sits inside a live CLI home.
pub fn verify_isolated_cli_home(home: &Path, extra_user_homes: &[&Path]) -> Result<(), String> {
    if !home.is_absolute() || home.components().any(|c| c == Component::ParentDir) {
        return Err(format!(
            "isolated CLI home {} must be an absolute path without `..`",
            home.display()
        ));
    }
    let lives = live_cli_homes(extra_user_homes);
    let shown = home.display();
    let resolved = match std::fs::symlink_metadata(home) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(format!("isolated CLI home {shown} is a symlink"));
        }
        Ok(meta) if !meta.is_dir() => {
            return Err(format!("isolated CLI home {shown} is not a directory"));
        }
        Ok(_) => home
            .canonicalize()
            .map_err(|error| format!("isolated CLI home {shown} does not resolve: {error}"))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            resolve_path_with_dangling(home)
                .ok_or_else(|| format!("isolated CLI home {shown} does not resolve"))?
        }
        Err(error) => return Err(format!("isolated CLI home {shown} is unreadable: {error}")),
    };
    let unidentified =
        |error: std::io::Error| format!("isolated CLI home {shown} has no file identity: {error}");
    let ancestry = ancestor_identities(&resolved).map_err(unidentified)?;
    let home_id = identity_if_present(&resolved).map_err(unidentified)?;
    match lives
        .iter()
        .find(|live| overlaps_live(&resolved, &ancestry, home_id, live, CASE_INSENSITIVE_PATHS))
    {
        Some(live) => Err(format!(
            "isolated CLI home {shown} overlaps the live CLI home {}",
            live.display()
        )),
        None => Ok(()),
    }
}

/// Launch-time resolution of `(provider, account_key)`'s isolated CLI home: the explicit one or the account's own Local home,
/// held to live-home isolation, a strict private `O_NOFOLLOW` chain and its persisted F292 pin; `None` when it has no Local home.
/// With an account database, an account without a source row is always refused.
pub fn resolve_and_verify_launch_home(
    daemon_state_dir: &Path,
    provider: &str,
    account_key: &str,
    explicit_home: Option<&Path>,
    extra_user_homes: &[&Path],
) -> Result<Option<PathBuf>, String> {
    resolve_and_verify_launch_home_with_case(
        daemon_state_dir,
        provider,
        account_key,
        explicit_home,
        extra_user_homes,
        CASE_INSENSITIVE_PATHS,
    )
}

pub(super) fn resolve_and_verify_launch_home_with_case(
    daemon_state_dir: &Path,
    provider: &str,
    account_key: &str,
    explicit_home: Option<&Path>,
    extra_user_homes: &[&Path],
    case_insensitive: bool,
) -> Result<Option<PathBuf>, String> {
    let state = daemon_state_dir.canonicalize().map_err(|error| {
        format!(
            "daemon state dir {} does not resolve: {error}",
            daemon_state_dir.display()
        )
    })?;
    let db_path = state.join(crate::storage::DATABASE_FILE);
    let db = match db_path.exists() {
        true => Some(
            Connection::open_with_flags(
                &db_path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|error| format!("account database is unreadable: {error}"))?,
        ),
        false => None,
    };
    let checked_explicit = |dir: &Path| -> Result<PathBuf, String> {
        verify_isolated_cli_home(dir, extra_user_homes)?;
        resolve_path_with_dangling(dir)
            .ok_or_else(|| format!("isolated CLI home {} does not resolve", dir.display()))
    };
    let managed =
        |resolved: &Path| is_under_managed_accounts_with_case(resolved, &state, case_insensitive);
    if let Some(db) = &db {
        let Some(row) = get(db, account_key).map_err(|error| error.to_string())? else {
            tracing::error!(
                code = "account_without_source",
                account_id = %account_key,
                %provider,
                "launch refused: the account has no source row"
            );
            return Err(format!(
                "account {account_key} is not registered; add it in Settings, Accounts"
            ));
        };
        if row.provider != provider {
            return Err(format!(
                "account {account_key} belongs to {}, not {provider}",
                row.provider
            ));
        }
        if !row.enabled {
            return Err(format!("account {account_key} is disabled"));
        }
        ensure_not_moving(db, &row)
            .and_then(|()| ensure_no_pending_move(db, &row.provider, &row.provider_account_id))
            .and_then(|()| ensure_supported_binding(&row))
            .map_err(|error| error.to_string())?;
        return match &row.binding {
            Binding::Local { home_path } => {
                verify_isolated_cli_home(home_path, extra_user_homes)?;
                verify_launch_account_home(
                    &state,
                    Some(db),
                    provider,
                    account_key,
                    home_path,
                    case_insensitive,
                )?;
                if let Some(dir) = explicit_home {
                    let explicit = checked_explicit(dir)?;
                    let registered = resolve_path_with_dangling(home_path);
                    if !registered.is_some_and(|registered| {
                        paths_match_with_case(&explicit, &registered, case_insensitive)
                    }) {
                        return Err(format!(
                            "explicit CLI home {} is not the registered Local home {} of account {account_key}",
                            dir.display(),
                            home_path.display()
                        ));
                    }
                }
                Ok(Some(home_path.clone()))
            }
            Binding::Cliproxy { .. } | Binding::Custom { .. } => match explicit_home {
                Some(dir) if managed(&checked_explicit(dir)?) => Err(format!(
                    "account {account_key} has no Local binding, so it cannot use account home {}",
                    dir.display()
                )),
                Some(dir) => Ok(Some(dir.to_path_buf())),
                None => Ok(None),
            },
        };
    }
    if let Some(dir) = explicit_home {
        let resolved = checked_explicit(dir)?;
        if !managed(&resolved) {
            return Ok(Some(dir.to_path_buf()));
        }
        verify_launch_account_home(
            &state,
            None,
            provider,
            account_key,
            &resolved,
            case_insensitive,
        )?;
        return Ok(Some(resolved));
    }
    if single_component("provider", provider).is_err()
        || single_component("account_id", account_key).is_err()
    {
        return Ok(None);
    }
    let home = state.join("accounts").join(provider).join(account_key);
    if std::fs::symlink_metadata(&home).is_err() {
        return Ok(None);
    }
    verify_isolated_cli_home(&home, extra_user_homes)?;
    verify_launch_account_home(&state, None, provider, account_key, &home, case_insensitive)?;
    Ok(Some(home))
}

/// `home` is exactly `<state>/accounts/<provider>/<account_key>`, a strict-0700 chain, and with a database its row is registered,
/// Local there, enabled, outside any pending move and holding a matching pin.
fn verify_launch_account_home(
    state: &Path,
    db: Option<&Connection>,
    provider: &str,
    account_key: &str,
    home: &Path,
    case_insensitive: bool,
) -> Result<(), String> {
    let shown = home.display();
    let misplaced = || {
        format!("account home {shown} is not exactly $STATE_DIR/accounts/{provider}/<account_id>")
    };
    let tail = strip_base_with_case(home, state, case_insensitive).ok_or_else(misplaced)?;
    let [root, dir_provider, Component::Normal(account_id)] = tail.as_slice() else {
        return Err(misplaced());
    };
    let same = |component: &Component<'_>, name: &str| {
        components_match(
            *component,
            Component::Normal(OsStr::new(name)),
            case_insensitive,
        )
    };
    if !same(root, "accounts") || !same(dir_provider, provider) {
        return Err(misplaced());
    }
    let account_id = account_id.to_str().ok_or_else(misplaced)?;
    single_component("account_id", account_id).map_err(|error| error.to_string())?;
    if !same(&Component::Normal(OsStr::new(account_id)), account_key) {
        return Err(format!(
            "account home {shown} belongs to account {account_id}, not {account_key}"
        ));
    }
    let parts = [
        OsStr::new("accounts"),
        OsStr::new(provider),
        OsStr::new(account_key),
    ];
    let chain = crate::containment::open_private_dir_chain(
        state,
        &parts,
        DirChainMode::VerifyStrictPrivate,
    )
    .map_err(|error| format!("account home {shown}: {error}"))?;
    let Some(db) = db else {
        return Ok(());
    };
    let account_id = account_key;
    let Some(row) = get(db, account_id).map_err(|error| error.to_string())? else {
        return Err(format!(
            "account {account_id} is not registered; add it in Settings, Accounts"
        ));
    };
    let owns = row.provider == provider
        && matches!(&row.binding, Binding::Local { home_path }
            if paths_match_with_case(home_path, home, case_insensitive));
    if !owns {
        return Err(format!(
            "account home {shown} is not the Local home of account {account_id}"
        ));
    }
    if !row.enabled {
        return Err(format!("account {account_id} is disabled"));
    }
    ensure_not_moving(db, &row)
        .and_then(|()| ensure_no_pending_move(db, &row.provider, &row.provider_account_id))
        .map_err(|error| error.to_string())?;
    match HomePin::load(db, account_id).map_err(|error| error.to_string())? {
        Some(pin)
            if !pin.matches_live(&HomePin::from_identities(&chain.identities), account_id) =>
        {
            Err(format!(
                "account home {shown} was replaced after it was created"
            ))
        }
        Some(_) => Ok(()),
        None => Err(format!("account home {shown} has no recorded home pin")),
    }
}
