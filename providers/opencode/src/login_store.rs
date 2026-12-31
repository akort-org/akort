//! The only code that decides which login an OpenCode folder holds: `opencode.db` once it has a credential table, else `auth.json`.

use std::fs::File;
use std::io::Read;
use std::os::fd::BorrowedFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use akort_accounts::upstream_identity::jwt_claims;
use akort_providers::pool::PoolError;
use akort_providers::private_dir::{open_regular_file_at, read_private_file_at};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::auth::{LOGIN_FILE, is_valid_provider_id};
use crate::create_private_dir;

const DB_FILE: &str = "opencode.db";
const WAL_FILE: &str = "opencode.db-wal";
pub(crate) const MAX_AUTH_FILE_BYTES: u64 = 1024 * 1024;
/// The same file holds every session, so a well-used one has hundreds of megabytes.
const MAX_DB_BYTES: u64 = 2 * 1024 * 1024 * 1024;
const COPY_ATTEMPTS: usize = 5;

const BUSY: &str = "OpenCode is writing its login database; try again";
const REFUSED_FILE: &str = "an OpenCode login file is not a private regular file of a usable size";
const NOT_COPIED: &str = "OpenCode's login database could not be copied";
const UNREADABLE_DB: &str = "OpenCode's login database cannot be read";
const BAD_ROW: &str = "OpenCode's login database holds a login that cannot be read";

/// The row OpenCode itself uses per integration; one it imported from `auth.json` has no `active` value at all.
const CURRENT_ROWS: &str = "SELECT id, integration_id, value, time_updated FROM (\
     SELECT id, integration_id, value, time_updated, row_number() OVER (\
     PARTITION BY integration_id ORDER BY active DESC, time_created DESC, id DESC) AS place \
     FROM credential WHERE integration_id IS NOT NULL) WHERE place = 1 ORDER BY id";

/// Why no login could be read; neither part quotes a secret.
#[derive(Debug)]
pub(crate) struct LoginReadError {
    pub(crate) reason: &'static str,
    detail: String,
}

impl LoginReadError {
    fn new(reason: &'static str, detail: impl std::fmt::Display) -> Self {
        Self {
            reason,
            detail: detail.to_string(),
        }
    }
}

impl std::fmt::Display for LoginReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.reason, self.detail)
    }
}

impl From<LoginReadError> for PoolError {
    fn from(error: LoginReadError) -> Self {
        Self::LaunchRefused(format!("opencode: {error}"))
    }
}

pub(crate) enum DbLogin {
    /// No file, or one without a `credential` table.
    Absent,
    /// The table exists, so it decides, also when it is empty.
    Present {
        /// By provider, in the form of `auth.json`.
        entries: Map<String, Value>,
        /// A login that OpenCode keeps outside its files, which no copy can carry.
        external: bool,
        mark: [u8; 32],
    },
}

/// The login of a folder whose database decides.
pub(crate) struct DbDecided {
    /// As `auth.json`; `None` when signed out.
    pub(crate) auth: Option<Vec<u8>>,
    /// Changes with every sign-in.
    pub(crate) mark: [u8; 32],
}

pub(crate) fn read_db(dir: BorrowedFd<'_>) -> Result<DbLogin, LoginReadError> {
    read_db_during(dir, &mut || {})
}

/// `during` runs in the middle of every copy, where a test lets OpenCode write.
pub(crate) fn read_db_during(
    dir: BorrowedFd<'_>,
    during: &mut dyn FnMut(),
) -> Result<DbLogin, LoginReadError> {
    for _ in 0..COPY_ATTEMPTS {
        match copy_db(dir, during)? {
            Copied::NoDatabase => return Ok(DbLogin::Absent),
            Copied::Torn => {}
            Copied::Whole(scratch) => return read_rows(&scratch.0.join(DB_FILE)),
        }
    }
    Err(LoginReadError::new(
        BUSY,
        format!("it changed during {COPY_ATTEMPTS} copies"),
    ))
}

/// `None` when `auth.json` alone decides. A database row wins, except over a token of the same login that Akort rotated into `auth.json`.
pub(crate) fn read_db_decided(dir: BorrowedFd<'_>) -> Result<Option<DbDecided>, LoginReadError> {
    let DbLogin::Present {
        mut entries, mark, ..
    } = read_db(dir)?
    else {
        return Ok(None);
    };
    if entries.is_empty() {
        return Ok(Some(DbDecided { auth: None, mark }));
    }
    let raw = read_auth_file(dir)?;
    let file = raw.as_deref().and_then(FileEntries::parse);
    if let Some(file) = &file {
        for (provider, row) in &mut entries {
            if let Some(other) = file.entries.get(provider)
                && is_rotation(row, other)
            {
                *row = other.clone();
            }
        }
    }
    // The bytes on disk when they say the same, so that OpenCode's own import of them does not look like a changed login.
    let same = file.is_some_and(|file| file.whole && file.entries == entries);
    let auth = match raw.filter(|_| same) {
        Some(raw) => raw,
        None => serde_json::to_vec(&entries)
            .map_err(|_| LoginReadError::new(BAD_ROW, "a login does not encode"))?,
    };
    Ok(Some(DbDecided {
        auth: Some(auth),
        mark,
    }))
}

pub(crate) fn read_account_auth_at(dir: BorrowedFd<'_>) -> Result<Option<Vec<u8>>, PoolError> {
    Ok(match read_db_decided(dir)? {
        Some(login) => login.auth,
        None => read_auth_file(dir)?,
    })
}

/// Whether anybody is signed in here, in whatever form; what cannot be read is an error, never "no".
pub(crate) fn holds_login(dir: BorrowedFd<'_>) -> Result<bool, LoginReadError> {
    match read_db(dir)? {
        DbLogin::Present {
            entries, external, ..
        } => Ok(external || !entries.is_empty()),
        DbLogin::Absent => match read_auth_file(dir)? {
            None => Ok(false),
            Some(bytes) => serde_json::from_slice::<Map<String, Value>>(&bytes)
                .map(|entries| !entries.is_empty())
                .map_err(|_| LoginReadError::new(crate::auth::INVALID_JSON_OBJECT, LOGIN_FILE)),
        },
    }
}

fn read_auth_file(dir: BorrowedFd<'_>) -> Result<Option<Vec<u8>>, LoginReadError> {
    read_private_file_at(dir, LOGIN_FILE, MAX_AUTH_FILE_BYTES)
        .map_err(|error| LoginReadError::new(REFUSED_FILE, error))
}

/// Holds a copy of the owner's logins, so a folder that stays behind is reported.
struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(code = "opencode_db_copy_left", path = %self.0.display(), %error, "could not remove a copy of OpenCode's login database");
        }
    }
}

enum Copied {
    NoDatabase,
    /// Something changed while it was copied.
    Torn,
    Whole(Scratch),
}

/// Equal only while a name leads to the same file and nobody wrote to it.
#[derive(PartialEq, Eq)]
struct FileState {
    file: (u64, u64),
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

fn open_file(dir: BorrowedFd<'_>, name: &str) -> Result<Option<(File, FileState)>, LoginReadError> {
    let opened = open_regular_file_at(dir, name, MAX_DB_BYTES)
        .map_err(|error| LoginReadError::new(REFUSED_FILE, error))?;
    let Some(file) = opened else {
        return Ok(None);
    };
    let meta = file
        .metadata()
        .map_err(|error| LoginReadError::new(NOT_COPIED, error))?;
    let state = FileState {
        file: (meta.dev(), meta.ino()),
        size: meta.size(),
        modified: (meta.mtime(), meta.mtime_nsec()),
        changed: (meta.ctime(), meta.ctime_nsec()),
    };
    Ok(Some((file, state)))
}

/// Copies the database and its write-ahead log, then looks both names up again: an open file alone would hide a replacement.
fn copy_db(dir: BorrowedFd<'_>, during: &mut dyn FnMut()) -> Result<Copied, LoginReadError> {
    let Some((db, db_before)) = open_file(dir, DB_FILE)? else {
        return Ok(Copied::NoDatabase);
    };
    let (wal, wal_before) = open_file(dir, WAL_FILE)?.unzip();
    let scratch =
        Scratch(std::env::temp_dir().join(format!("akort-oc-db-{}", uuid::Uuid::now_v7())));
    create_private_dir(&scratch.0).map_err(|error| LoginReadError::new(NOT_COPIED, error))?;
    copy_file(db, &scratch.0.join(DB_FILE))?;
    during();
    if let Some(wal) = wal {
        copy_file(wal, &scratch.0.join(WAL_FILE))?;
    }
    let state_now = |name: &str| open_file(dir, name).map(|found| found.map(|(_, state)| state));
    let unchanged = state_now(DB_FILE)? == Some(db_before) && state_now(WAL_FILE)? == wal_before;
    Ok(match unchanged {
        true => Copied::Whole(scratch),
        false => Copied::Torn,
    })
}

fn copy_file(from: File, to: &Path) -> Result<(), LoginReadError> {
    let failed = |error: std::io::Error| LoginReadError::new(NOT_COPIED, error);
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(to)
        .map_err(failed)?;
    let copied = std::io::copy(&mut from.take(MAX_DB_BYTES + 1), &mut out).map_err(failed)?;
    match copied <= MAX_DB_BYTES {
        true => Ok(()),
        false => Err(LoginReadError::new(REFUSED_FILE, "it grew past the limit")),
    }
}

/// `path` is our own copy, opened for writing because SQLite has to replay the log into it.
fn read_rows(path: &Path) -> Result<DbLogin, LoginReadError> {
    let failed = |error: rusqlite::Error| LoginReadError::new(UNREADABLE_DB, error);
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags).map_err(failed)?;
    let table =
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'credential')";
    if !conn
        .query_row(table, [], |row| row.get::<_, bool>(0))
        .map_err(failed)?
    {
        return Ok(DbLogin::Absent);
    }
    let mut statement = conn.prepare(CURRENT_ROWS).map_err(failed)?;
    let mut rows = statement.query([]).map_err(failed)?;
    let (mut entries, mut external) = (Map::new(), false);
    let mut mark = Sha256::new();
    while let Some(row) = rows.next().map_err(failed)? {
        let bad = |error: rusqlite::Error| LoginReadError::new(BAD_ROW, error);
        let id: String = row.get(0).map_err(bad)?;
        let provider: String = row.get(1).map_err(bad)?;
        let value: String = row.get(2).map_err(bad)?;
        let updated: i64 = row.get(3).map_err(bad)?;
        for part in [&id, &provider, &value, &updated.to_string()] {
            mark.update((part.len() as u64).to_le_bytes());
            mark.update(part);
        }
        if !is_valid_provider_id(&provider) {
            return Err(LoginReadError::new(
                BAD_ROW,
                "its provider has no usable id",
            ));
        }
        let bad = |what| LoginReadError::new(BAD_ROW, format!("the login of {provider} {what}"));
        let value: Value = serde_json::from_str(&value).map_err(|_| bad("is not JSON"))?;
        match RowLogin::parse(&value).ok_or_else(|| bad("has an unknown form"))? {
            RowLogin::Entry(entry) => {
                entries.insert(provider, entry);
            }
            RowLogin::SignedOut => {
                tracing::warn!(code = "opencode_db_login_blank", %provider, "OpenCode keeps a login without a token; it counts as signed out");
            }
            RowLogin::External => {
                external = true;
                tracing::warn!(code = "opencode_db_login_external", %provider, "OpenCode keeps this login outside its database, so it cannot be copied");
            }
        }
    }
    Ok(DbLogin::Present {
        entries,
        external,
        mark: mark.finalize().into(),
    })
}

enum RowLogin {
    Entry(Value),
    /// OpenCode blanks the tokens of a login that its provider ended.
    SignedOut,
    External,
}

impl RowLogin {
    /// `None` for a value OpenCode 2.x does not write.
    fn parse(value: &Value) -> Option<Self> {
        let text = |name: &str| value.get(name).and_then(Value::as_str);
        let blank = |token: &str| token.trim().is_empty();
        let metadata = value.get("metadata").and_then(Value::as_object);
        match text("type")? {
            "key" => {
                let key = text("key")?;
                // `auth.json` holds text only, and OpenCode drops a whole entry with anything else in it.
                let metadata = metadata.map(|all| {
                    let texts = all.iter().filter(|(_, value)| value.is_string());
                    texts.map(|(k, v)| (k.clone(), v.clone())).collect()
                });
                Some(match blank(key) {
                    true => Self::SignedOut,
                    false => Self::Entry(key_entry(key, metadata)),
                })
            }
            "oauth" => {
                let (access, refresh) = (text("access")?, text("refresh")?);
                let expires = finite(value.get("expires"))?;
                if blank(access) || blank(refresh) {
                    return Some(Self::SignedOut);
                }
                let of = |name: &str| metadata?.get(name)?.as_str();
                let owner = (of("accountID"), of("enterpriseUrl"));
                Some(Self::Entry(oauth_entry(access, refresh, expires, owner)))
            }
            "external" => Some(Self::External),
            _ => None,
        }
    }
}

fn finite(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| value.as_f64().is_some_and(f64::is_finite))
}

fn key_entry(key: &str, metadata: Option<Map<String, Value>>) -> Value {
    let mut entry = Map::from_iter([("type".into(), json!("api")), ("key".into(), json!(key))]);
    if let Some(metadata) = metadata.filter(|metadata| !metadata.is_empty()) {
        entry.insert("metadata".into(), Value::Object(metadata));
    }
    Value::Object(entry)
}

fn oauth_entry(
    access: &str,
    refresh: &str,
    expires: &Value,
    (account_id, enterprise_url): (Option<&str>, Option<&str>),
) -> Value {
    let mut entry = Map::from_iter([
        ("type".into(), json!("oauth")),
        ("access".into(), json!(access)),
        ("refresh".into(), json!(refresh)),
        ("expires".into(), expires.clone()),
    ]);
    for (name, value) in [("accountId", account_id), ("enterpriseUrl", enterprise_url)] {
        if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
            entry.insert(name.into(), json!(value));
        }
    }
    Value::Object(entry)
}

/// The entries of `auth.json`, each as OpenCode imports it into its database.
struct FileEntries {
    entries: Map<String, Value>,
    /// Every entry was understood.
    whole: bool,
}

impl FileEntries {
    /// `None` for a file that OpenCode ignores too.
    fn parse(bytes: &[u8]) -> Option<Self> {
        let Ok(raw) = serde_json::from_slice::<Map<String, Value>>(bytes) else {
            tracing::warn!(
                code = "opencode_auth_file_ignored",
                "auth.json is not a JSON object; OpenCode's database alone decides the login"
            );
            return None;
        };
        let (count, mut entries) = (raw.len(), Map::new());
        for (provider, entry) in &raw {
            if let Some(entry) = Self::imported(entry) {
                entries.insert(provider.trim_end_matches('/').to_owned(), entry);
            }
        }
        let whole = entries.len() == count;
        Some(Self { entries, whole })
    }

    fn imported(entry: &Value) -> Option<Value> {
        let text = |name: &str| entry.get(name).and_then(Value::as_str);
        match text("type")? {
            "api" => {
                let metadata = entry.get("metadata").and_then(Value::as_object).cloned();
                Some(key_entry(text("key")?, metadata))
            }
            "wellknown" => Some(key_entry(text("token")?, None)),
            "oauth" => {
                let expires = finite(entry.get("expires"))?;
                let owner = (text("accountId"), text("enterpriseUrl"));
                Some(oauth_entry(
                    text("access")?,
                    text("refresh")?,
                    expires,
                    owner,
                ))
            }
            _ => None,
        }
    }
}

struct OAuthFields<'a> {
    access: &'a str,
    expires: f64,
    account_id: Option<&'a str>,
    enterprise_url: Option<&'a str>,
}

impl<'a> OAuthFields<'a> {
    fn parse(value: &'a Value) -> Option<Self> {
        let text = |name: &str| value.get(name).and_then(Value::as_str);
        if text("type")? != "oauth" || text("refresh")?.trim().is_empty() {
            return None;
        }
        let optional = |name: &str| match value.get(name) {
            None | Some(Value::Null) => Some(None),
            Some(Value::String(text)) => Some(Some(text.as_str())),
            Some(_) => None,
        };
        Some(Self {
            access: text("access").filter(|access| !access.trim().is_empty())?,
            expires: finite(value.get("expires"))?.as_f64()?,
            account_id: optional("accountId")?,
            enterprise_url: optional("enterpriseUrl")?,
        })
    }

    fn same_login(&self, other: &Self) -> bool {
        self.account_id == other.account_id
            && self.enterprise_url == other.enterprise_url
            && !name_two_people(self.access, other.access)
    }
}

/// Tokens often name their owner even where the entry does not.
fn name_two_people(one: &str, other: &str) -> bool {
    let (Some(one), Some(other)) = (jwt_claims(one), jwt_claims(other)) else {
        return false;
    };
    match (&one.sub, &other.sub, &one.email, &other.email) {
        (Some(one), Some(other), ..) => one != other,
        (_, _, Some(one), Some(other)) => !one.eq_ignore_ascii_case(other),
        _ => false,
    }
}

/// Whether `candidate` is `current` after a refresh: the same login with a later expiry. OpenCode writes 0 for "never expires".
pub(crate) fn is_rotation(current: &Value, candidate: &Value) -> bool {
    let (Some(current), Some(candidate)) =
        (OAuthFields::parse(current), OAuthFields::parse(candidate))
    else {
        return false;
    };
    current.expires != 0.0 && candidate.expires > current.expires && current.same_login(&candidate)
}
