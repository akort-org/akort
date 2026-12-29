// SPDX-License-Identifier: AGPL-3.0-only

//! Pure workspace deduplication and recency helpers.

use std::collections::{BTreeMap, BTreeSet};

pub const ACTIVE_RECENCY_DAYS: i64 = 14;
pub const OLDER_RECENCY_DAYS: i64 = 90;

const MS_PER_MINUTE: i64 = 60_000;
const MS_PER_HOUR: i64 = 60 * MS_PER_MINUTE;
const MS_PER_DAY: i64 = 24 * MS_PER_HOUR;
const ACTIVE_WINDOW_MS: i64 = ACTIVE_RECENCY_DAYS * MS_PER_DAY;
const OLDER_WINDOW_MS: i64 = OLDER_RECENCY_DAYS * MS_PER_DAY;

fn non_empty_trimmed(opt: Option<&str>) -> Option<&str> {
    opt.map(str::trim).filter(|s| !s.is_empty())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkspaceSourceKind {
    T3Code,
    ClaudeCode,
    Codex,
    LocalRepo,
}

impl WorkspaceSourceKind {
    pub fn badge_label(self) -> &'static str {
        match self {
            Self::T3Code => "T3",
            Self::ClaudeCode => "Cl",
            Self::Codex => "Cx",
            Self::LocalRepo => "Git",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::T3Code => "T3 Code",
            Self::ClaudeCode => "Claude Code",
            Self::Codex => "Codex",
            Self::LocalRepo => "Local Repo",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecencyBucket {
    Active14d,
    Older15To90d,
    ArchivedStale,
}

pub fn classify_recency_bucket(
    updated_at_ms: Option<i64>,
    now_ms: i64,
    archived: bool,
) -> RecencyBucket {
    match updated_at_ms {
        None => RecencyBucket::ArchivedStale,
        _ if archived => RecencyBucket::ArchivedStale,
        Some(ts) if now_ms.saturating_sub(ts) <= ACTIVE_WINDOW_MS => RecencyBucket::Active14d,
        Some(ts) if now_ms.saturating_sub(ts) <= OLDER_WINDOW_MS => RecencyBucket::Older15To90d,
        Some(_) => RecencyBucket::ArchivedStale,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceCandidate {
    pub canonical_path: String,
    pub display_name: Option<String>,
    pub source: WorkspaceSourceKind,
    pub thread_count: u32,
    pub latest_activity_ms: Option<i64>,
    pub archived: bool,
    pub manifest_id: Option<String>,
    pub item_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceManifestBinding {
    pub manifest_id: String,
    pub source: WorkspaceSourceKind,
    pub item_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredWorkspace {
    pub canonical_path: String,
    pub display_name: String,
    pub sources: Vec<WorkspaceSourceKind>,
    pub thread_count: u32,
    pub latest_activity_ms: Option<i64>,
    pub bucket: RecencyBucket,
    pub manifest_bindings: Vec<WorkspaceManifestBinding>,
}

pub fn normalize_workspace_key(path: &str) -> Option<String> {
    let trimmed = akort_proto::strip_windows_verbatim_drive(path.trim());
    if !akort_proto::is_absolute_folder_path(trimmed)
        || trimmed.chars().any(char::is_control)
        || trimmed.split(['/', '\\']).any(|s| matches!(s, "." | ".."))
    {
        return None;
    }
    let normalized = akort_proto::normalize_folder_path(trimmed);
    if normalized.starts_with('/') && normalized.contains("//") {
        let parts: Vec<&str> = normalized.split('/').filter(|s| !s.is_empty()).collect();
        return Some(format!("/{}", parts.join("/")));
    }
    Some(normalized)
}

#[derive(Default)]
struct WorkspaceAccumulator {
    display_name: Option<(WorkspaceSourceKind, String)>,
    sources: BTreeSet<WorkspaceSourceKind>,
    threads_by_manifest: BTreeMap<(WorkspaceSourceKind, Option<String>), u32>,
    latest_activity_ms: Option<i64>,
    has_active_or_local: bool,
    bindings: BTreeMap<(WorkspaceSourceKind, String), BTreeSet<String>>,
}

pub fn merge_and_deduplicate_workspaces(
    candidates: Vec<WorkspaceCandidate>,
    now_ms: i64,
) -> Vec<DiscoveredWorkspace> {
    let mut grouped: BTreeMap<String, WorkspaceAccumulator> = BTreeMap::new();
    for c in candidates {
        let Some(key) = normalize_workspace_key(&c.canonical_path) else {
            continue;
        };
        let acc = grouped.entry(key).or_default();
        acc.sources.insert(c.source);
        let manifest_key = non_empty_trimmed(c.manifest_id.as_deref()).map(str::to_owned);
        let count = acc
            .threads_by_manifest
            .entry((c.source, manifest_key.clone()))
            .or_default();
        *count = count.saturating_add(c.thread_count);
        acc.latest_activity_ms = acc.latest_activity_ms.max(c.latest_activity_ms);
        acc.has_active_or_local |= !c.archived || c.source == WorkspaceSourceKind::LocalRepo;
        if let Some(name) = non_empty_trimmed(c.display_name.as_deref()) {
            let next = (c.source, name.to_owned());
            if acc.display_name.as_ref().is_none_or(|curr| next < *curr) {
                acc.display_name = Some(next);
            }
        }
        if let Some(mid) = manifest_key {
            acc.bindings
                .entry((c.source, mid))
                .or_default()
                .extend(c.item_ids.into_iter().filter(|id| !id.is_empty()));
        }
    }

    let mut workspaces: Vec<DiscoveredWorkspace> = grouped
        .into_iter()
        .map(|(canonical_path, acc)| {
            let mut per_source: BTreeMap<WorkspaceSourceKind, u32> = BTreeMap::new();
            for ((source, _), count) in acc.threads_by_manifest {
                let slot = per_source.entry(source).or_default();
                *slot = (*slot).max(count);
            }
            let thread_count = per_source.into_values().fold(0u32, u32::saturating_add);
            DiscoveredWorkspace {
                display_name: acc.display_name.map(|(_, n)| n).unwrap_or_else(|| {
                    akort_proto::normalize_tracked_folder_name(&canonical_path, "")
                }),
                sources: acc.sources.into_iter().collect(),
                thread_count,
                latest_activity_ms: acc.latest_activity_ms,
                bucket: classify_recency_bucket(
                    acc.latest_activity_ms,
                    now_ms,
                    !acc.has_active_or_local,
                ),
                manifest_bindings: acc
                    .bindings
                    .into_iter()
                    .map(|((source, manifest_id), ids)| WorkspaceManifestBinding {
                        manifest_id,
                        source,
                        item_ids: ids.into_iter().collect(),
                    })
                    .collect(),
                canonical_path,
            }
        })
        .collect();

    workspaces.sort_by(|a, b| {
        b.latest_activity_ms
            .cmp(&a.latest_activity_ms)
            .then_with(|| b.thread_count.cmp(&a.thread_count))
            .then_with(|| {
                a.display_name
                    .to_ascii_lowercase()
                    .cmp(&b.display_name.to_ascii_lowercase())
            })
            .then_with(|| a.canonical_path.cmp(&b.canonical_path))
    });
    workspaces
}

pub fn is_raw_project_key_title(title: &str, project_key: Option<&str>) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty() || uuid::Uuid::parse_str(trimmed).is_ok() {
        return true;
    }
    if project_key.map(str::trim) == Some(trimmed)
        && let Some((prefix, suffix)) = trimmed.rsplit_once('-')
    {
        return !prefix.is_empty()
            && suffix.len() == 8
            && suffix.bytes().all(|b| b.is_ascii_hexdigit());
    }
    false
}

pub fn format_relative_recency(updated_at_ms: Option<i64>, now_ms: i64) -> String {
    let Some(ts) = updated_at_ms else {
        return "older".to_owned();
    };
    match now_ms.saturating_sub(ts) {
        d if d < MS_PER_MINUTE => "now".to_owned(),
        d if d < MS_PER_HOUR => format!("{}m", d / MS_PER_MINUTE),
        d if d < MS_PER_DAY => format!("{}h", d / MS_PER_HOUR),
        d => match d / MS_PER_DAY {
            days if days < 7 => format!("{days}d"),
            days if days < 30 => format!("{}w", days / 7),
            days if days < 360 => format!("{}mo", days / 30),
            _ => "older".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RecencyBucket::*;
    use WorkspaceSourceKind::*;

    const NOW: i64 = 1_800_000_000_000;
    type Src = WorkspaceSourceKind;
    type Cand = WorkspaceCandidate;

    fn mk(p: &str, s: Src, n: u32, age: Option<i64>, a: bool) -> Cand {
        Cand {
            canonical_path: p.to_owned(),
            display_name: None,
            source: s,
            thread_count: n,
            latest_activity_ms: age.map(|dt| NOW - dt),
            archived: a,
            manifest_id: None,
            item_ids: Vec::new(),
        }
    }

    fn named(mut c: Cand, name: &str) -> Cand {
        c.display_name = Some(name.to_owned());
        c
    }

    fn bind(mut c: Cand, mid: &str, ids: &[&str]) -> Cand {
        c.manifest_id = Some(mid.to_owned());
        c.item_ids = ids.iter().map(|s| (*s).to_owned()).collect();
        c
    }

    #[test]
    fn recency_buckets_and_relative_formatting() {
        let (m, h, d) = (MS_PER_MINUTE, MS_PER_HOUR, MS_PER_DAY);
        for (dt, is_arch, want) in [
            (Some(0), false, Active14d),
            (Some(-5 * m), false, Active14d),
            (Some(14 * d), false, Active14d),
            (Some(14 * d + 1), false, Older15To90d),
            (Some(15 * d), false, Older15To90d),
            (Some(90 * d), false, Older15To90d),
            (Some(90 * d + 1), false, ArchivedStale),
            (Some(91 * d), false, ArchivedStale),
            (None, false, ArchivedStale),
            (Some(0), true, ArchivedStale),
        ] {
            let ts = dt.map(|x| NOW - x);
            assert_eq!(classify_recency_bucket(ts, NOW, is_arch), want);
        }
        for (dt, want) in [
            (Some(-10_000), "now"),
            (Some(2 * m), "2m"),
            (Some(14 * m), "14m"),
            (Some(3 * h), "3h"),
            (Some(5 * d), "5d"),
            (Some(21 * d), "3w"),
            (Some(60 * d), "2mo"),
            (Some(400 * d), "older"),
            (None, "older"),
        ] {
            assert_eq!(format_relative_recency(dt.map(|x| NOW - x), NOW), want);
        }
    }

    #[test]
    fn workspace_dedup_normalization_and_sorting() {
        let (h, d) = (MS_PER_HOUR, MS_PER_DAY);
        for (raw, want) in [
            ("/", "/"),
            ("/dev//ak///", "/dev/ak"),
            (r"C:\w\", r"C:\w"),
            (r"C:\", r"C:\"),
        ] {
            assert_eq!(normalize_workspace_key(raw).as_deref(), Some(want));
        }
        for bad in ["", "  ", "rel/repo", "/a/../b", "/a/./b", "/a\0b"] {
            assert_eq!(normalize_workspace_key(bad), None);
        }
        let c1 = mk("/w/ak/", Codex, 3, Some(2 * d), true);
        let c2 = named(mk("/w/ak", T3Code, 5, Some(h), false), "Akort");
        let c3 = named(mk("/w/ak//", Codex, 2, Some(5 * d), true), "cx");
        let rows = vec![
            bind(c1, "cx", &["i2", "i1"]),
            bind(c2, "t3", &["t1", "t1"]),
            bind(c3, "cx", &["i1", "i3"]),
            named(mk("/w/b", ClaudeCode, 4, Some(20 * d), false), "same"),
            named(mk("/w/a", ClaudeCode, 4, Some(20 * d), false), "Same"),
            named(mk("/w/m", ClaudeCode, 9, Some(20 * d), false), "Zeta"),
            named(mk("/w/o", T3Code, 1, Some(d), true), "Old"),
            mk("/w/l", T3Code, 1, Some(3 * d), true),
            mk("/w/l", LocalRepo, 0, None, true),
            mk("/w/z", LocalRepo, 50, None, false),
            mk("rel/x", LocalRepo, 99, Some(0), false),
        ];
        let out = merge_and_deduplicate_workspaces(rows, NOW);
        let paths: Vec<&str> = out.iter().map(|w| w.canonical_path.as_str()).collect();
        let want_p = ["/w/ak", "/w/o", "/w/l", "/w/m", "/w/a", "/w/b", "/w/z"];
        assert_eq!(paths, want_p);
        let w = &out[0];
        let got0 = (w.display_name.as_str(), w.thread_count, w.bucket);
        assert_eq!(got0, ("Akort", 10, Active14d));
        assert_eq!(w.sources, [T3Code, Codex]);
        assert_eq!(w.manifest_bindings[0].item_ids, ["t1"]);
        assert_eq!(w.manifest_bindings[1].item_ids, ["i1", "i2", "i3"]);
        let got_b = [out[1].bucket, out[2].bucket, out[3].bucket, out[6].bucket];
        let want_b = [ArchivedStale, Active14d, Older15To90d, ArchivedStale];
        assert_eq!(got_b, want_b);
        let badges = [T3Code, ClaudeCode, Codex, LocalRepo].map(Src::badge_label);
        assert_eq!(badges, ["T3", "Cl", "Cx", "Git"]);
        assert_eq!(LocalRepo.display_name(), "Local Repo");
    }

    #[test]
    fn repeated_manifests_same_source_do_not_double_count_threads() {
        let (h, h2, h3) = (
            Some(MS_PER_HOUR),
            Some(2 * MS_PER_HOUR),
            Some(3 * MS_PER_HOUR),
        );
        let rows = vec![
            bind(mk("/w/ak", T3Code, 12, h, false), "t3-m1", &["a1"]),
            bind(mk("/w/ak", T3Code, 8, h, false), "t3-m1", &["a2"]),
            bind(mk("/w/ak", T3Code, 20, h2, false), "t3-m2", &["b1"]),
            bind(mk("/w/ak", ClaudeCode, 12, h, false), "cl-m1", &["c1"]),
            bind(mk("/w/ak", ClaudeCode, 7, h3, false), "cl-m2", &["c2"]),
            bind(mk("/w/ak", Codex, 10, h, false), "cx-m1", &["x1"]),
            bind(mk("/w/solo", T3Code, 20, h, false), "s1", &["s1"]),
            bind(mk("/w/solo", T3Code, 20, h, false), "s2", &["s2"]),
        ];
        let out = merge_and_deduplicate_workspaces(rows, NOW);
        let ak = out.iter().find(|w| w.canonical_path == "/w/ak").unwrap();
        let solo = out.iter().find(|w| w.canonical_path == "/w/solo").unwrap();
        assert_eq!(ak.thread_count, 42);
        assert_eq!(solo.thread_count, 20);
        assert_eq!(ak.sources, [T3Code, ClaudeCode, Codex]);
        assert_eq!(ak.manifest_bindings.len(), 5);
        assert_eq!(
            normalize_workspace_key(r"\\?\C:\Users\dev\akort\"),
            Some(r"C:\Users\dev\akort".to_owned())
        );
        assert_eq!(normalize_workspace_key(r"\\?\UNC\server\share\akort"), None);
    }

    #[test]
    fn raw_project_key_title_detection() {
        assert!(is_raw_project_key_title("", None));
        assert!(is_raw_project_key_title("   ", Some("akort")));
        assert!(is_raw_project_key_title(
            "e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1",
            None
        ));
        assert!(is_raw_project_key_title(
            "  E4CC0AFC-8E8D-4E2C-9B66-CDEBA4F1CCB1  ",
            Some("other")
        ));
        assert!(is_raw_project_key_title(
            "horizonmc-8604f0f7",
            Some("horizonmc-8604f0f7")
        ));
        assert!(is_raw_project_key_title(
            "  my-app-DEADBEEF ",
            Some("my-app-DEADBEEF")
        ));
        assert!(!is_raw_project_key_title("horizonmc-8604f0f7", None));
        assert!(!is_raw_project_key_title(
            "horizonmc-8604f0f7",
            Some("other-8604f0f7")
        ));
        assert!(!is_raw_project_key_title("horizonmc", Some("horizonmc")));
        assert!(!is_raw_project_key_title(
            "horizonmc-8604f0f",
            Some("horizonmc-8604f0f")
        ));
        assert!(!is_raw_project_key_title(
            "horizonmc-8604f0f7a",
            Some("horizonmc-8604f0f7a")
        ));
        assert!(!is_raw_project_key_title(
            "horizonmc-8604f0fg",
            Some("horizonmc-8604f0fg")
        ));
        assert!(!is_raw_project_key_title("-8604f0f7", Some("-8604f0f7")));
        assert!(!is_raw_project_key_title("Akort", Some("akort-12345678")));
        assert!(!is_raw_project_key_title("my-app-deadbeef", None));
        assert!(!is_raw_project_key_title(
            "my-app-deadbeef",
            Some("my-app-deadbeef-12345678")
        ));
        assert!(!is_raw_project_key_title(
            "my-app-deadbeef",
            Some("e4cc0afc-8e8d-4e2c-9b66-cdeba4f1ccb1")
        ));
    }
}
