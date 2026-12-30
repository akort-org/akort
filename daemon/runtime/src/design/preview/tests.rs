// SPDX-License-Identifier: AGPL-3.0-only
use std::sync::Arc;

use akort_design::ir::CapabilityDiagnostic;
use akort_design_host::DesignHostError;
use akort_proto::v1;
use tonic::Code;

use super::cache::{Drawing, RenderCache, render_key};
use super::job_status;
use super::report::{Failure, MAX_DIAGNOSTICS, Report, TRUNCATED_RULE};
use super::rows::{NewRow, RowKind};
use super::scope::PreviewScope;
use super::source::{PreviewSource, RenderOptions, checked_stem};
use super::work::StoredBlob;

fn blob(sha256: &str) -> StoredBlob {
    StoredBlob {
        sha256: sha256.to_owned(),
        size_bytes: 1,
    }
}

fn scope(mission: Option<&str>, project: Option<&str>) -> PreviewScope {
    PreviewScope {
        mission_id: mission.map(str::to_owned),
        project_id: project.map(str::to_owned),
    }
}

fn report(notes: usize) -> Report {
    let note = CapabilityDiagnostic {
        code: "Note".to_owned(),
        node_id: None,
        message: "text".to_owned(),
    };
    let mut report = Report::default();
    report.add_notes(&vec![note; notes]);
    report
}

fn diagnostics(report: Report) -> Vec<v1::DesignDiagnosticItem> {
    let mut response = v1::RenderDesignPreviewResponse::default();
    report.write_to(&mut response);
    response.diagnostics
}

#[test]
fn only_diagnostics_over_the_limit_are_cut_and_counted() {
    let all = diagnostics(report(MAX_DIAGNOSTICS));
    assert_eq!(all.len(), MAX_DIAGNOSTICS);
    assert!(all.iter().all(|item| item.rule == "Note"));

    // Bounding twice, as a cached report is, must not count again.
    let cut = diagnostics(report(MAX_DIAGNOSTICS + 1).bounded());
    assert_eq!(cut.len(), MAX_DIAGNOSTICS);
    let last = cut.last().unwrap();
    assert_eq!(last.rule, TRUNCATED_RULE);
    assert!(last.message.starts_with("2 more "), "{}", last.message);
}

#[test]
fn a_failure_keeps_its_place_ahead_of_the_limit() {
    let error = DesignHostError::Io("gone".to_owned());
    let failure = Failure::new(&error, report(MAX_DIAGNOSTICS));
    assert_eq!(failure.reason, "IO_ERROR: design i/o failed: gone");
    let items = diagnostics(failure.report);
    assert_eq!(
        (items[0].rule.as_str(), items[0].severity.as_str()),
        ("IO_ERROR", "error")
    );
    assert_eq!(items.len(), MAX_DIAGNOSTICS);
}

#[test]
fn a_row_id_depends_on_author_scope_kind_and_content() {
    let base = scope(Some("m"), Some("p"));
    let id = |kind, sha: &str, author: &str, scope: &PreviewScope| {
        NewRow::new(kind, &blob(sha), author, scope).id
    };
    let first = id(RowKind::Picture, "aa", "mission:m", &base);
    assert_eq!(first.len(), "design-png-".len() + 64);
    let others = [
        id(RowKind::Bundle, "aa", "mission:m", &base),
        id(RowKind::Picture, "ab", "mission:m", &base),
        id(RowKind::Picture, "aa", "device", &base),
        id(
            RowKind::Picture,
            "aa",
            "mission:m",
            &scope(Some("m2"), Some("p")),
        ),
        id(
            RowKind::Picture,
            "aa",
            "mission:m",
            &scope(Some("mp"), None),
        ),
    ];
    assert!(others.iter().all(|other| *other != first), "{others:?}");
}

#[test]
fn the_cache_drops_the_least_recently_used_entry() {
    let drawing = || {
        Arc::new(Drawing {
            png: blob("aa"),
            width: 1,
            height: 1,
            report: Report::default(),
        })
    };
    let cache = RenderCache::new(2);
    cache.put("a".to_owned(), drawing());
    cache.put("b".to_owned(), drawing());
    assert!(cache.get("a").is_some());
    cache.put("c".to_owned(), drawing());
    assert!(cache.get("b").is_none());
    assert!(cache.get("a").is_some() && cache.get("c").is_some());

    let off = RenderCache::new(0);
    off.put("a".to_owned(), drawing());
    assert!(off.get("a").is_none());
}

#[test]
fn the_render_key_covers_every_option_and_the_fonts() {
    let options = |node: Option<&str>, scale, max_edge| RenderOptions {
        node: node.map(str::to_owned),
        scale,
        max_edge,
    };
    let keys = [
        render_key("aa", &options(None, 1.0, 1200), None),
        render_key("ab", &options(None, 1.0, 1200), None),
        render_key("aa", &options(Some("n"), 1.0, 1200), None),
        render_key("aa", &options(None, 2.0, 1200), None),
        render_key("aa", &options(None, 1.0, 1201), None),
        render_key("aa", &options(None, 1.0, 1200), Some("fonts")),
    ];
    let distinct: std::collections::BTreeSet<_> = keys.iter().collect();
    assert_eq!(distinct.len(), keys.len());
}

#[test]
fn source_keys_keep_kind_scope_and_path_apart() {
    let at = |path: &str| PreviewSource::Workspace {
        root: "/w".into(),
        path: path.to_owned(),
    };
    let base = scope(Some("m"), Some("p"));
    let key = at("a.akd").key(&base);
    assert_eq!(key, r#"("path", Some("m"), Some("p"), "a.akd")"#);
    assert_ne!(key, at("b.akd").key(&base));
    assert_ne!(key, at("a.akd").key(&scope(None, Some("p"))));
    assert_ne!(key, PreviewSource::Inline("a.akd".to_owned()).key(&base));
}

#[test]
fn only_clean_relative_design_paths_are_accepted() {
    assert_eq!(checked_stem("screens/home.v2.akdesign").unwrap(), "home.v2");
    for bad in [
        "",
        "/a.akd",
        "-a.akd",
        "../a.akd",
        "a/./b.akd",
        "a//b.akd",
        "a\\b.akd",
        "a\0.akd",
        "c:a.akd",
        ".akd",
        "a.png",
    ] {
        let status = checked_stem(bad).unwrap_err();
        assert_eq!(status.code(), Code::InvalidArgument, "{bad:?}");
    }
}

#[test]
fn job_failures_map_to_their_status() {
    let panicked = DesignHostError::Panicked {
        message: "boom".to_owned(),
    };
    for (error, code) in [
        (DesignHostError::Busy, Code::ResourceExhausted),
        (DesignHostError::Stalled, Code::ResourceExhausted),
        (DesignHostError::DeadlineExceeded, Code::DeadlineExceeded),
        (panicked, Code::Internal),
        (DesignHostError::Io("full".to_owned()), Code::Internal),
    ] {
        assert_eq!(job_status(error).code(), code);
    }
}
