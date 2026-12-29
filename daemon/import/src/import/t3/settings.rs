// SPDX-License-Identifier: AGPL-3.0-only
//! MCP servers and preferences from Umcode JSON settings, imported only when proven plain.

mod args;
mod json;
mod plain;
mod preferences;
mod runners;
mod server;
mod variables;

use std::collections::{HashMap, HashSet};

use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

use self::json::{Key, Pairs, is_null, is_repeated, lenient, pairs};
use self::plain::{plain, plain_name, slug};
use self::server::{Checked, Outcome, check, same_transport};
use crate::import::commit::mcp::normalize_mcp_server_key;
use crate::import::snapshots::{
    Dir, Entry, Loaded, MAX_RECORD_BYTES, MigrationMcpServer, MigrationPlan, load_bounded,
};
use crate::import::umcode::SkippedMarker;

const SETTINGS: &str = "settings.json";
const FILES: [&str; 2] = [SETTINGS, "mcp.json"];
const OVERRIDES: &str = "projectSettingsOverrides";
const SERVER_MAPS: [&str; 3] = ["mcpServers", "mcp.servers", "servers"];
const TOP_KEYS: [&str; 9] = [
    "mcpServers",
    "mcp",
    "mcp.servers",
    "servers",
    OVERRIDES,
    "defaultModelSelection",
    "defaultProvider",
    "defaultModel",
    "defaultEffort",
];
const MARKER_KIND: &str = "mcp_server";
const DIGEST_LETTERS: usize = 10;

struct File {
    name: &'static str,
    bytes: Vec<u8>,
}

/// Servers of one place: global, or one project's overrides.
struct Scope<'a> {
    project: Key<'a>,
    servers: Pairs<'a>,
    /// The surrounding key occurs twice, so no entry can be trusted.
    ambiguous: bool,
}

#[derive(Default)]
struct Found<'a> {
    global: Vec<Scope<'a>>,
    overrides: Vec<Scope<'a>>,
    unreadable: bool,
}

pub(super) fn read_settings(dir: &Dir, plan: &mut MigrationPlan) {
    let mut unreadable = false;
    let mut files = Vec::new();
    for name in FILES {
        let cause = match dir.stat(name) {
            None => continue,
            Some((Entry::File, _)) => match dir
                .open_file(name)
                .and_then(|file| load_bounded(file, MAX_RECORD_BYTES))
            {
                Ok(Loaded::Bytes(bytes)) => {
                    files.push(File { name, bytes });
                    continue;
                }
                Ok(Loaded::TooLarge) => "too_large",
                Err(_) => "not_readable",
            },
            Some(_) => "not_a_file",
        };
        tracing::warn!(reason = "umcode_settings_unreadable", file = name, cause);
        unreadable = true;
    }
    read_files(files, unreadable, plan);
}

fn read_files(mut files: Vec<File>, mut unreadable: bool, plan: &mut MigrationPlan) {
    for file in &mut files {
        lenient(&mut file.bytes);
    }
    let mut tops = Vec::new();
    for file in &files {
        let Ok(text) = std::str::from_utf8(&file.bytes) else {
            let cause = "not_utf8";
            tracing::warn!(
                reason = "umcode_settings_unreadable",
                file = file.name,
                cause
            );
            unreadable = true;
            continue;
        };
        match pairs(text, Some(&TOP_KEYS)) {
            Ok(top) => tops.push((file.name, top)),
            Err(err) => {
                tracing::warn!(
                    reason = "umcode_settings_unreadable",
                    file = file.name,
                    line = err.line(),
                    column = err.column()
                );
                unreadable = true;
            }
        }
    }

    let mut found = Found::default();
    for (name, top) in &tops {
        global_servers(top, &mut found);
        if *name == SETTINGS {
            preferences::read(top, plan);
            override_servers(top, &mut found);
        }
    }

    let manual = import_servers(&found, plan);
    if manual > 0 {
        tracing::warn!(reason = "umcode_mcp_manual", count = manual);
        let title = if manual == 1 {
            "1 MCP server needs manual setup".to_owned()
        } else {
            format!("{manual} MCP servers need manual setup")
        };
        marker(plan, "settings:mcp_manual", title);
    }
    if found.unreadable {
        tracing::warn!(
            reason = "umcode_settings_unreadable",
            cause = "unexpected_shape"
        );
    }
    if unreadable || found.unreadable {
        marker(
            plan,
            "settings:unreadable",
            "Umcode settings could not be read".to_owned(),
        );
    }
}

fn marker(plan: &mut MigrationPlan, source_path: &str, title: String) {
    plan.markers.push(SkippedMarker {
        source_path: source_path.to_owned(),
        item_kind: MARKER_KIND,
        title,
    });
}

fn values<'a, 'p>(top: &'p Pairs<'a>, key: &'p str) -> impl Iterator<Item = &'a RawValue> + 'p {
    top.iter()
        .filter(move |(name, raw)| name.as_deref() == Some(key) && !is_null(raw))
        .map(|(_, raw)| *raw)
}

fn global_servers<'a>(top: &Pairs<'a>, found: &mut Found<'a>) {
    let mut maps: Vec<(&'a RawValue, bool)> = Vec::new();
    for key in SERVER_MAPS {
        let ambiguous = is_repeated(top, key);
        maps.extend(values(top, key).map(|raw| (raw, ambiguous)));
    }
    let twice = is_repeated(top, "mcp");
    for raw in values(top, "mcp") {
        match pairs(raw.get(), Some(&["servers"])) {
            Ok(mcp) => {
                let ambiguous = twice || is_repeated(&mcp, "servers");
                maps.extend(values(&mcp, "servers").map(|raw| (raw, ambiguous)));
            }
            Err(_) => found.unreadable = true,
        }
    }
    for (raw, ambiguous) in maps {
        match pairs(raw.get(), None) {
            Ok(servers) => found.global.push(Scope {
                project: None,
                servers,
                ambiguous,
            }),
            Err(_) => found.unreadable = true,
        }
    }
}

fn override_servers<'a>(top: &Pairs<'a>, found: &mut Found<'a>) {
    let mut projects = Vec::new();
    for raw in values(top, OVERRIDES) {
        match pairs(raw.get(), None) {
            Ok(list) => projects.extend(list),
            Err(_) => found.unreadable = true,
        }
    }
    let twice = is_repeated(top, OVERRIDES);
    let ambiguous: Vec<bool> = {
        let ids = repeated(names(&projects));
        let is_twice = |(id, _): &(Key<'_>, _)| id.as_deref().is_some_and(|id| ids.contains(id));
        projects
            .iter()
            .map(|project| twice || is_twice(project))
            .collect()
    };
    for ((id, settings), ambiguous) in projects.into_iter().zip(ambiguous) {
        if is_null(settings) {
            continue;
        }
        let Ok(project) = pairs(settings.get(), Some(&["mcpServers"])) else {
            found.unreadable = true;
            continue;
        };
        let ambiguous = ambiguous || is_repeated(&project, "mcpServers");
        for raw in values(&project, "mcpServers") {
            match pairs(raw.get(), None) {
                Ok(servers) => found.overrides.push(Scope {
                    project: id.clone(),
                    servers,
                    ambiguous,
                }),
                Err(_) => found.unreadable = true,
            }
        }
    }
}

fn names<'p>(pairs: &'p Pairs<'_>) -> impl Iterator<Item = &'p str> {
    pairs.iter().filter_map(|(name, _)| name.as_deref())
}

fn repeated<'a>(names: impl Iterator<Item = &'a str>) -> HashSet<&'a str> {
    let mut seen = HashSet::new();
    names.filter(|name| !seen.insert(*name)).collect()
}

/// Adds every proven server to `plan` and returns how many need manual setup.
fn import_servers(found: &Found<'_>, plan: &mut MigrationPlan) -> usize {
    let mut manual = 0;
    let mut candidates: Vec<MigrationMcpServer> = Vec::new();
    let mut global: HashMap<&str, (&RawValue, Option<Checked>)> = HashMap::new();

    let twice = repeated(found.global.iter().flat_map(|scope| names(&scope.servers)));
    for scope in &found.global {
        for (name, def) in &scope.servers {
            let name = name.as_deref().filter(|name| !twice.contains(name));
            let Some(name) = name.filter(|_| !scope.ambiguous) else {
                manual += 1;
                continue;
            };
            let checked = match check(def) {
                Outcome::Plain(checked) => Some(checked),
                Outcome::ToggleOnly | Outcome::Refused => None,
            };
            let server = checked
                .as_ref()
                .filter(|_| plain_name(name))
                .and_then(|checked| finish(format!("mcp:{name}"), name.to_owned(), checked, None));
            match server {
                Some(server) => candidates.push(server),
                None => manual += 1,
            }
            global.insert(name, (def, checked));
        }
    }

    let projects = known_projects(plan);
    for scope in &found.overrides {
        let place = scope.project.as_deref().and_then(|id| place(id, &projects));
        let twice = repeated(names(&scope.servers));
        for (name, def) in &scope.servers {
            let name = name.as_deref().filter(|name| !twice.contains(name));
            let Some(name) = name.filter(|_| !scope.ambiguous) else {
                manual += 1;
                continue;
            };
            let base = global.get(name);
            if base.is_some_and(|(global, _)| same_transport(global, def)) {
                continue;
            }
            let checked = match check(def) {
                Outcome::Plain(checked) => checked,
                Outcome::ToggleOnly => continue,
                Outcome::Refused => {
                    manual += 1;
                    continue;
                }
            };
            let base = base.and_then(|(_, checked)| checked.as_ref());
            if base.is_some_and(|base| base.stores_the_same(&checked)) {
                continue;
            }
            let server = place
                .as_ref()
                .filter(|_| plain_name(name))
                .and_then(|(segment, slug)| {
                    finish(
                        format!("mcp:{segment}/{name}"),
                        format!("{name}-{slug}"),
                        &checked,
                        base.and_then(|base| base.enabled),
                    )
                });
            match server {
                Some(server) => candidates.push(server),
                None => manual += 1,
            }
        }
    }
    drop(projects);

    let paths = repeated(candidates.iter().map(|s| s.source_path.as_str()));
    let keys: Vec<String> = candidates
        .iter()
        .map(|s| normalize_mcp_server_key(&s.server_key))
        .collect();
    let same_key = repeated(keys.iter().map(String::as_str));
    let unique: Vec<bool> = candidates
        .iter()
        .zip(&keys)
        .map(|(s, key)| !paths.contains(s.source_path.as_str()) && !same_key.contains(key.as_str()))
        .collect();
    for (server, unique) in candidates.into_iter().zip(unique) {
        if unique {
            plan.mcp_servers.push(server);
        } else {
            manual += 1;
        }
    }
    manual
}

/// The derived path, label and stored key are checked again, whatever they were made of.
fn finish(
    source_path: String,
    key: String,
    checked: &Checked,
    inherited: Option<bool>,
) -> Option<MigrationMcpServer> {
    if !(plain(&source_path) && plain_name(&key) && plain(&normalize_mcp_server_key(&key))) {
        return None;
    }
    checked.build(source_path, key, inherited)
}

/// Project id to title, for the imported projects and the worktree projects folded into them.
fn known_projects(plan: &MigrationPlan) -> HashMap<String, String> {
    let title_of: HashMap<&str, &str> = plan
        .projects
        .iter()
        .map(|p| (p.source_path.as_str(), p.title.as_str()))
        .collect();
    let folded = plan
        .project_source_aliases
        .iter()
        .filter_map(|(old, new)| Some((old.strip_prefix("project:")?, title_of.get(new.as_str())?)))
        .map(|(id, title)| (id.to_owned(), (*title).to_owned()));
    plan.projects
        .iter()
        .map(|p| (p.project_key.clone(), p.title.clone()))
        .chain(folded)
        .collect()
}

/// Path segment and title slug of a known project; `None` when either could hold a secret.
fn place(id: &str, projects: &HashMap<String, String>) -> Option<(String, String)> {
    let slug = slug(projects.get(id)?)?;
    if is_canonical_uuid(id) {
        let letters: String = Sha256::digest(id.as_bytes())
            .iter()
            .take(DIGEST_LETTERS)
            .map(|byte| char::from(b'a' + byte % 26))
            .collect();
        return Some((format!("project-{letters}"), slug));
    }
    let simple = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':');
    (id.bytes().all(simple) && plain(id)).then(|| (id.to_owned(), slug))
}

fn is_canonical_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => matches!(byte, b'0'..=b'9' | b'a'..=b'f'),
        })
}
