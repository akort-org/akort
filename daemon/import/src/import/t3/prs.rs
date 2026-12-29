// SPDX-License-Identifier: AGPL-3.0-only
//! Reads and deduplicates the pull request links of a thread tree.
#![allow(dead_code)]

#[cfg(test)]
mod tests;

use std::collections::HashSet;

use rusqlite::types::ValueRef;
use serde_json::Value;

use super::reader::{Query, ReadError, Reader};
use super::schema::Schema;
use super::todos::{MAX_PAYLOAD_CHARS, text_at, warn_json};
use crate::import::snapshots::{MAX_TITLE_BYTES, clip_clean, scrub_title};
use crate::import::source::scrub_session_text;
use crate::import::umcode::{AgentSlot, LoadedPr};

const V2_THREADS: &str = "orchestration_v2_projection_threads";
const MAX_V1_LINKS: usize = 64;
const MAX_NAME_BYTES: usize = 255;
const MAX_URL_BYTES: usize = 2_048;

const V1_FILTER: &str =
    "FROM projection_thread_pull_requests WHERE thread_id = ?1 AND source <> 'stack-dismissed'";

#[derive(Debug, Default)]
pub(super) struct PrLinks {
    /// One entry per pull request, in link order: children first, the root last.
    pub prs: Vec<LoadedPr>,
    /// Links left out because their number, host, repository or URL is not usable.
    pub invalid: usize,
}

/// `threads` holds the ids of one tree in tree order, each with its kept agent.
pub(super) fn read_prs(
    main: &Reader<'_>,
    schema: &Schema,
    threads: &[(String, AgentSlot)],
) -> Result<PrLinks, ReadError> {
    let mut found = Collector::default();
    let read = found.read(main, schema, threads);
    if found.links.invalid > 0 {
        tracing::warn!(reason = "umcode_pr_invalid", count = found.links.invalid);
    }
    if found.redacted > 0 {
        tracing::warn!(reason = "umcode_text_redacted", count = found.redacted);
    }
    warn_json("umcode_pr_links", found.unreadable);
    read.map(|()| found.links)
}

#[derive(Default)]
struct Collector {
    links: PrLinks,
    seen: HashSet<String>,
    unreadable: usize,
    redacted: usize,
}

/// One stored link; a field is None when it is missing or has the wrong type.
struct RawLink {
    host: Option<String>,
    repository: Option<String>,
    number: Option<u64>,
    url: Option<String>,
    snapshot: Option<Value>,
}

impl Collector {
    fn read(
        &mut self,
        main: &Reader<'_>,
        schema: &Schema,
        threads: &[(String, AgentSlot)],
    ) -> Result<(), ReadError> {
        let is_root = |slot: AgentSlot| slot == AgentSlot::Root;
        let children = threads.iter().filter(|(_, slot)| !is_root(*slot));
        let root = threads.iter().filter(|(_, slot)| is_root(*slot));
        for (thread_id, owner) in children.chain(root) {
            let is_v2 = schema.has_table(V2_THREADS) && self.v2_thread(main, thread_id, *owner)?;
            if !is_v2 && schema.has_table("projection_threads") {
                self.v1_thread(main, thread_id, *owner)?;
            }
        }
        Ok(())
    }

    /// False when the thread has no V2 row.
    fn v2_thread(
        &mut self,
        main: &Reader<'_>,
        thread_id: &str,
        owner: AgentSlot,
    ) -> Result<bool, ReadError> {
        let guarded = |value: &str| {
            format!(
                "CASE WHEN length(payload_json) <= {MAX_PAYLOAD_CHARS} THEN
                   CASE WHEN json_valid(payload_json) THEN {value} END END"
            )
        };
        let sql = format!(
            "SELECT {}, {}, {} FROM {V2_THREADS} WHERE thread_id = ?1",
            guarded("COALESCE(json_type(payload_json, '$.pullRequests'), 'absent')"),
            guarded("json_extract(payload_json, '$.pullRequests')"),
            guarded("json_extract(payload_json, '$.linkedPullRequest')"),
        );
        let query = Query {
            name: "umcode_pr_links",
            sql: &sql,
        };
        let row = main.one(query, &[&thread_id], |row| {
            Ok((text_at(row, 0)?, text_at(row, 1)?, text_at(row, 2)?))
        })?;
        let Some((kind, links, linked)) = row else {
            return Ok(false);
        };
        let parse = |text: Option<String>| text.map(|text| serde_json::from_str::<Value>(&text));
        match kind.as_deref() {
            Some("array") => match parse(links) {
                Some(Ok(Value::Array(links))) => {
                    for link in links {
                        if link.get("source").and_then(Value::as_str) != Some("stack-dismissed") {
                            self.add(owner, json_link(link, false));
                        }
                    }
                }
                _ => self.unreadable += 1,
            },
            Some("absent") => match parse(linked) {
                None => {}
                Some(Ok(link @ Value::Object(_))) => self.add(owner, json_link(link, true)),
                Some(_) => self.unreadable += 1,
            },
            _ => self.unreadable += 1,
        }
        Ok(true)
    }

    fn v1_thread(
        &mut self,
        main: &Reader<'_>,
        thread_id: &str,
        owner: AgentSlot,
    ) -> Result<(), ReadError> {
        let sql = format!(
            "SELECT substr(CAST(host AS TEXT), 1, {name}), substr(CAST(repository AS TEXT), 1, {name}), number,
               substr(CAST(url AS TEXT), 1, {url}),
               CASE WHEN length(snapshot_json) > {MAX_PAYLOAD_CHARS} THEN '' ELSE CAST(snapshot_json AS TEXT) END
             {V1_FILTER} LIMIT {limit}",
            name = MAX_NAME_BYTES + 1,
            url = MAX_URL_BYTES + 1,
            limit = MAX_V1_LINKS + 1,
        );
        let query = Query {
            name: "umcode_pr_links_v1",
            sql: &sql,
        };
        let mut rows = main.rows(query, &[&thread_id], |row| {
            let number = match row.get_ref(2)? {
                ValueRef::Integer(number) => u64::try_from(number).ok(),
                _ => None,
            };
            let link = RawLink {
                host: text_at(row, 0)?,
                repository: text_at(row, 1)?,
                number,
                url: text_at(row, 3)?,
                snapshot: None,
            };
            Ok((link, text_at(row, 4)?))
        })?;
        if rows.len() > MAX_V1_LINKS {
            let count = Query {
                name: "umcode_pr_links_v1_count",
                sql: &format!("SELECT COUNT(*) {V1_FILTER}"),
            };
            let found = main.one(count, &[&thread_id], |row| row.get::<_, i64>(0))?;
            rows.truncate(MAX_V1_LINKS);
            tracing::warn!(reason = "umcode_prs_capped", found, kept = rows.len());
        }
        for (mut link, snapshot) in rows {
            if let Some(text) = snapshot {
                // A bare string is not a snapshot, so `add` counts it as unreadable.
                link.snapshot = Some(serde_json::from_str(&text).unwrap_or(Value::from("")));
            }
            self.add(owner, link);
        }
        Ok(())
    }

    fn add(&mut self, owner: AgentSlot, link: RawLink) {
        let Some((host, repository, number)) = identity(&link) else {
            self.links.invalid += 1;
            return;
        };
        let key = format!("{host}/{repository}#{number}").to_lowercase();
        if !self.seen.insert(key) {
            return;
        }
        let snapshot = link.snapshot.unwrap_or(Value::Null);
        if !matches!(snapshot, Value::Null | Value::Object(_)) {
            self.unreadable += 1;
        }
        let field = |name: &str| snapshot.get(name).and_then(Value::as_str);
        let mut branch = |name: &str| match field(name) {
            Some(raw) if valid_branch(raw) => raw.to_owned(),
            Some(_) => {
                self.redacted += 1;
                String::new()
            }
            None => String::new(),
        };
        let (base, branch) = (branch("baseBranch"), branch("headBranch"));
        let state = match field("state") {
            Some("open") if snapshot.get("isDraft") == Some(&Value::Bool(true)) => "draft",
            Some("open") => "open",
            Some("closed") => "closed",
            Some("merged") => "merged",
            _ => "state unknown",
        };
        let (forge_key, repo_id) = if host == "github.com" {
            ("github".to_owned(), repository)
        } else {
            (host.clone(), format!("{host}/{repository}"))
        };
        self.links.prs.push(LoadedPr {
            owner,
            lane_title: lane_title(number, field("title").unwrap_or_default(), state),
            forge_key,
            repo_id,
            number,
            base,
            branch,
            merged: state == "merged",
        });
    }
}

/// `legacy` is the single link of old threads, which has no host of its own.
fn json_link(mut link: Value, legacy: bool) -> RawLink {
    let text = |name: &str| link.get(name).and_then(Value::as_str).map(str::to_owned);
    let url = text("url");
    let host = if legacy {
        url.as_deref()
            .and_then(web_url)
            .map(|(host, _)| host.to_owned())
    } else {
        text("host")
    };
    RawLink {
        host,
        repository: text("repository"),
        number: link.get("number").and_then(Value::as_u64),
        url,
        snapshot: link.get_mut("snapshot").map(Value::take),
    }
}

/// Lowercase host, repository path and number, or None when any part or the URL is not usable.
fn identity(link: &RawLink) -> Option<(String, String, u64)> {
    let host = link.host.as_deref()?.trim().to_ascii_lowercase();
    let repository = link.repository.as_deref()?.trim();
    let number = link.number.filter(|number| *number > 0)?;
    let (_, path) = web_url(link.url.as_deref()?.trim())?;
    let github = host == "github.com";
    if !valid_host(&host) || !valid_repository(repository, github) {
        return None;
    }
    let in_url = path
        .get(..repository.len())
        .filter(|start| github && start.eq_ignore_ascii_case(repository));
    Some((host, in_url.unwrap_or(repository).to_owned(), number))
}

/// Host without port or userinfo, and the path without its first slash, query or fragment.
fn web_url(url: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = url.split_once("://")?;
    let web = scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http");
    if !web || url.len() > MAX_URL_BYTES || url.contains(|c: char| c.is_control() || c == '\\') {
        return None;
    }
    let rest = rest.split(['?', '#']).next()?;
    let (authority, path) = rest.split_once('/')?;
    let host = authority.rsplit('@').next()?;
    valid_host(&host.to_ascii_lowercase()).then_some(())?;
    Some((host.split(':').next()?, path))
}

fn valid_host(host: &str) -> bool {
    let (name, port) = match host.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (host, None),
    };
    host.len() <= MAX_NAME_BYTES
        && port.is_none_or(|port| port.parse::<u16>().is_ok())
        && name.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        })
        && holds_no_secret(host)
}

fn valid_repository(repository: &str, github: bool) -> bool {
    let extra = if github { "" } else { "~+ " };
    let segment_ok = |segment: &str| {
        !matches!(segment, "" | "." | "..")
            && segment
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c) || extra.contains(c))
    };
    repository.len() <= MAX_NAME_BYTES
        && (!github || repository.split('/').count() == 2)
        && repository.split('/').all(segment_ok)
        && holds_no_secret(repository)
}

/// Git forbids these characters in a ref, so nothing with userinfo or a query gets through.
fn valid_branch(branch: &str) -> bool {
    !branch.is_empty()
        && branch.len() <= MAX_NAME_BYTES
        && !branch.contains(|c: char| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c))
        && holds_no_secret(branch)
}

/// The scrubber reads `a/b` as one token, so each path segment is checked too.
fn holds_no_secret(text: &str) -> bool {
    std::iter::once(text).chain(text.split('/')).all(|part| {
        let scrubbed = scrub_session_text(part);
        scrubbed.fully_scrubbed && scrubbed.text == part
    })
}

fn lane_title(number: u64, title: &str, state: &str) -> String {
    let prefix = format!("#{number}");
    let suffix = format!(" · {state}");
    let room = MAX_TITLE_BYTES - prefix.len() - suffix.len() - 1;
    let title = clip_clean(&scrub_title(title), room);
    let gap = if title.is_empty() { "" } else { " " };
    format!("{prefix}{gap}{title}{suffix}")
}
