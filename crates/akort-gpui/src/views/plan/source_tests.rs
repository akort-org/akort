//! Production plan sources stay free of fixture data.

use std::fs;
use std::path::{Path, PathBuf};

fn collect_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).expect("plan source directory is readable") {
        let path = entry.expect("plan source entry is readable").path();
        if path.is_dir() {
            collect_sources(&path, out);
        } else if !path.ends_with("tests.rs") && !path.ends_with("source_tests.rs") {
            out.push(path);
        }
    }
}

#[test]
fn plan_production_source_contains_no_atlas_or_hardcoded_lock_fixtures() {
    let views = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/views");
    let mut sources = vec![views.join("plan.rs")];
    collect_sources(&views.join("plan"), &mut sources);
    for required in ["plan/card.rs", "plan/toolbar.rs", "plan/canvas/footer.rs"] {
        assert!(
            sources.contains(&views.join(required)),
            "scan must reach {required}"
        );
    }
    let mut prod = String::new();
    for path in &sources {
        let src = fs::read_to_string(path).expect("plan source is readable");
        prod.push_str(src.split("#[cfg(test)]").next().unwrap_or(&src));
    }
    for forbidden in [
        "shadow::atlas",
        "NODE_LOCATION_STREAM",
        "MILESTONE_01",
        "STREAM_RS",
        "Milestone 01",
        "M01 · 18 verified",
        "stream.rs",
        "Fallback marker",
        "atlas-app",
        "atlas-api",
        "CourierMap",
        "b21a4dc",
        "9f1c2e0",
        "7d3e5a2",
    ] {
        assert!(
            !prod.contains(forbidden),
            "production plan source must not contain {forbidden}"
        );
    }
}
