// SPDX-License-Identifier: AGPL-3.0-only
//! Reads and deduplicates the pull request links of a thread tree.

#[cfg(test)]
mod tests;

use std::collections::HashSet;

use rusqlite::types::ValueRef;
use serde_json::Value;

use super::reader::{Query, ReadError, Reader};
use super::schema::Schema;
use super::threads::bounds::{Count, MAX_COUNTED_ROWS, count_rows, whole_sql};
use super::todos::{MAX_PAYLOAD_BYTES, report_json, text_at};
use crate::import::snapshots::{MAX_TITLE_BYTES, clip_clean, scrub_title};
use crate::import::source::scrub_session_text;
use crate::import::umcode::{AgentSlot, LoadedPr};

const V2_THREADS: &str = "orchestration_v2_projection_threads";
/// Added by a later V1 migration, so an old database has none.
pub(super) const V1_PRS: &str = "projection_thread_pull_requests";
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
    /// Links beyond the read limit.
    pub unread: usize,
    /// The stored links of a thread cannot be read.
    pub unreadable: bool,
}

/// `threads` holds the ids of one tree in tree order, each with its kept agent.
pub(super) fn read_prs(
    main: &Reader<'_>,
    schema: &Schema,
    threads: &[(String, AgentSlot)],
) -> Result<PrLinks, ReadError> {
    let mut found = Collector::default();
    let read = found.read(main, schema, threads);
    let report = main.report();
    report.lost("umcode_pr_invalid", None, found.links.invalid);
    report.lost("umcode_text_redacted", None, found.redacted);
    report_json(main, "umcode_pr_links", found.unreadable);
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
            // An older inline link is reported once by the thread list.
            if !is_v2 && schema.has_table(V1_PRS) {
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
                "CASE WHEN length(CAST(payload_json AS BLOB)) <= {MAX_PAYLOAD_BYTES} THEN
                   CASE WHEN json_valid(payload_json) THEN {value} END END"
            )
        };
        let sql = format!(
            "SELECT {}, {}, {} FROM {V2_THREADS} WHERE thread_id = ?1",
            guarded("CASE json_type(payload_json) WHEN 'object' THEN COALESCE(json_type(payload_json, '$.pullRequests'), 'absent') END"),
            guarded("json_extract(payload_json, '$.pullRequests')"),
            // `x` is no JSON, so a link of another type is reported.
            guarded("CASE COALESCE(json_type(payload_json, '$.linkedPullRequest'), 'null') WHEN 'null' THEN NULL
                       WHEN 'object' THEN json_extract(payload_json, '$.linkedPullRequest') ELSE 'x' END"),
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
                _ => self.links_unreadable(),
            },
            Some("absent") => match parse(linked) {
                None => {}
                Some(Ok(link @ Value::Object(_))) => self.add(owner, json_link(link, true)),
                Some(_) => self.links_unreadable(),
            },
            _ => self.links_unreadable(),
        }
        Ok(true)
    }

    fn links_unreadable(&mut self) {
        self.unreadable += 1;
        self.links.unreadable = true;
    }

    fn v1_thread(
        &mut self,
        main: &Reader<'_>,
        thread_id: &str,
        owner: AgentSlot,
    ) -> Result<(), ReadError> {
        const NAME: &str = "umcode_pr_links_v1";
        let sql = format!(
            "SELECT {}, {}, number, {},
               CASE WHEN length(CAST(snapshot_json AS BLOB)) > {MAX_PAYLOAD_BYTES} THEN '' ELSE CAST(snapshot_json AS TEXT) END
             {V1_FILTER} LIMIT {}",
            whole_sql("host", MAX_NAME_BYTES),
            whole_sql("repository", MAX_NAME_BYTES),
            whole_sql("url", MAX_URL_BYTES),
            MAX_V1_LINKS + 1,
        );
        let query = Query {
            name: NAME,
            sql: &sql,
        };
        let mut read = 0;
        main.rows(query, &[&thread_id], |row| {
            read += 1;
            if read > MAX_V1_LINKS {
                return Ok(());
            }
            let number = match row.get_ref(2)? {
                ValueRef::Integer(number) => u64::try_from(number).ok(),
                _ => None,
            };
            // A bare string is not a snapshot, so `add` counts it as unreadable.
            let snapshot =
                text_at(row, 4)?.map(|text| serde_json::from_str(&text).unwrap_or(Value::from("")));
            let link = RawLink {
                host: text_at(row, 0)?,
                repository: text_at(row, 1)?,
                number,
                url: text_at(row, 3)?,
                snapshot,
            };
            self.add(owner, link);
            Ok(())
        })?;
        if read > MAX_V1_LINKS {
            let Count { rows: found, more } = count_rows(main, NAME, V1_FILTER, &[&thread_id])?;
            self.links.unread += found.saturating_sub(MAX_V1_LINKS) + usize::from(more);
            if more {
                main.report()
                    .beyond("umcode_prs_not_counted", NAME, MAX_COUNTED_ROWS);
            }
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
            .map(|(authority, path)| legacy_host(authority, path))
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

/// Umcode keys a link by its port only on forges people host themselves, told by the URL shape.
fn legacy_host(authority: &str, path: &str) -> String {
    let (host, port) = authority.split_once(':').unwrap_or((authority, ""));
    let host = host.to_ascii_lowercase();
    let github = host.split('.').any(|label| label == "github");
    let forgejo = path.contains("/pulls/") && !github;
    let azure = path.contains("_git/") && path.contains("/pullrequest/");
    if port.is_empty() || !(forgejo || azure) {
        host
    } else {
        format!("{host}:{port}")
    }
}

/// Host with a port that is not the default of its scheme, without userinfo, and the path without its first slash, query or fragment.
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
    let default_port = if scheme.eq_ignore_ascii_case("https") {
        ":443"
    } else {
        ":80"
    };
    Some((host.strip_suffix(default_port).unwrap_or(host), path))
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
