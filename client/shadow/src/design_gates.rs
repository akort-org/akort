//! `ListDesignGates` over the demo plan, from the same gate as the single read.

use super::lists::target;
use super::world::{Row, World};
use super::{ShadowControls, Shared};
use crate::{ClientError, v1};

type R<T> = Result<T, ClientError>;

const UI_SUFFIXES: [&str; 10] = [
    ".tsx",
    ".jsx",
    ".vue",
    ".svelte",
    ".css",
    ".scss",
    ".html",
    ".akd",
    ".akdesign",
    ".fig",
];
/// As many as the daemon lists per step.
const MAX_UI_SCOPES: usize = 8;
const UI_FOLDERS: [&str; 2] = ["ui", "components"];

/// The daemon's `is_ui_scope`: any folder may hold a UI file.
fn is_ui_scope(scope: &str) -> bool {
    let (folders, file) = scope.rsplit_once('/').unwrap_or(("", scope));
    file.is_empty()
        || file == "akdesign.toml"
        || UI_SUFFIXES.iter().any(|suffix| file.ends_with(suffix))
        || folders.split('/').any(|name| UI_FOLDERS.contains(&name))
}

fn block_of(gate: &v1::DesignGate) -> v1::DesignGateBlock {
    let has_design = gate
        .artifact
        .as_ref()
        .is_some_and(|artifact| artifact.source.is_some());
    if !has_design {
        v1::DesignGateBlock::NoDesign
    } else if gate.state() == v1::DesignGateState::Revise {
        v1::DesignGateBlock::ChangesRequested
    } else {
        v1::DesignGateBlock::AwaitingReview
    }
}

/// What the plan alone says about one step.
struct Step {
    node_id: String,
    ui_scopes: Vec<String>,
    refused: bool,
}

impl World {
    fn gate_steps(&self, mission_id: &str) -> Vec<Step> {
        self.nodes
            .iter()
            .filter(|(_, rec)| rec.mission_id == mission_id && !rec.done)
            .map(|(node_id, _)| Step {
                node_id: node_id.clone(),
                ui_scopes: self
                    .file_locks
                    .values()
                    .filter(|lock| {
                        lock.holder_lane_id == *node_id && is_ui_scope(&lock.canonical_path)
                    })
                    .map(|lock| lock.canonical_path.clone())
                    .collect(),
                refused: self.check_design_gate(node_id).is_err(),
            })
            .collect()
    }
}

impl Shared {
    pub(crate) fn list_design_gates(
        &self,
        req: v1::ListDesignGatesRequest,
    ) -> R<v1::ListDesignGatesResponse> {
        let asked = target(&req.window);
        let mission_id = asked.mission_id.clone().unwrap_or_default();
        if mission_id.is_empty() {
            return Err(ClientError::InvalidArgument(
                "window.target.mission_id is required".into(),
            ));
        }
        let steps = self.world.lock().gate_steps(&mission_id);
        let mut rows = Vec::new();
        for mut step in steps {
            let gate = self.get_design_gate(v1::Target {
                environment_id: asked.environment_id.clone(),
                mission_id: Some(mission_id.clone()),
                node_id: Some(step.node_id.clone()),
                entity_id: Some(step.node_id.clone()),
                ..Default::default()
            })?;
            // Only a UI step is refused; its owner's declared files count without a lock.
            let required = step.refused || !step.ui_scopes.is_empty();
            if !required && gate.artifact.is_none() {
                continue;
            }
            step.ui_scopes.truncate(MAX_UI_SCOPES);
            let row = v1::DesignGateRow {
                required,
                block: step.refused.then(|| block_of(&gate) as i32),
                ui_scopes: step.ui_scopes,
                gate: Some(gate),
                ..Default::default()
            };
            rows.push(Row::new(step.node_id.clone(), step.node_id, row));
        }
        let scope = format!("design_gates|{mission_id}");
        let paged = self.world.lock().page(&scope, req.window.as_ref(), rows)?;
        Ok(v1::ListDesignGatesResponse {
            rows: paged.rows,
            page: Some(paged.page),
            at: Some(paged.at),
        })
    }
}

impl ShadowControls {
    /// Lets each step of `(node_id, path)` own one more file; `false` if one of them owns none yet.
    pub fn seed_step_files(&self, files: &[(&str, &str)]) -> bool {
        let mut world = self.shared.world.lock();
        let mut added = Vec::with_capacity(files.len());
        for (node_id, path) in files {
            let mut held = world.file_locks.values();
            let Some(lock) = held.find(|lock| lock.holder_lane_id == *node_id) else {
                return false;
            };
            let id = format!("lock-{node_id}-{path}");
            let lock = v1::FileLock {
                r#ref: Some(world.r("file_lock", &id, 1)),
                canonical_path: (*path).to_owned(),
                ..lock.clone()
            };
            added.push((id, lock));
        }
        world.file_locks.extend(added);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::is_ui_scope;
    use crate::atlas::{MISSION_LIVE, NODE_LOCATION_STREAM, NODE_MAP_VIEW, NODE_ROUTE_REPLAY};
    use crate::{ShadowBackend, v1};

    #[test]
    fn a_step_that_gets_a_ui_file_waits_for_a_design() {
        let (backend, controls) = ShadowBackend::atlas();
        let blocks = || {
            let window = v1::Window {
                target: Some(v1::Target {
                    mission_id: Some(MISSION_LIVE.to_owned()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let request = v1::ListDesignGatesRequest {
                window: Some(window),
            };
            let rows = backend.shared.list_design_gates(request).unwrap().rows;
            let blocks = rows.into_iter().map(|row| (row.ui_scopes, row.block));
            blocks.collect::<Vec<_>>()
        };
        assert!(blocks().is_empty());
        assert!(!controls.seed_step_files(&[
            (NODE_MAP_VIEW, "src/map/MapView.tsx"),
            (NODE_ROUTE_REPLAY, "src/Replay.tsx"),
        ]));
        assert!(blocks().is_empty());

        assert!(controls.seed_step_files(&[(NODE_LOCATION_STREAM, "src/courier/StatusCard.tsx")]));
        let no_design = Some(v1::DesignGateBlock::NoDesign as i32);
        let files = vec!["src/courier/StatusCard.tsx".to_owned()];
        assert_eq!(blocks(), [(files, no_design)]);
    }

    #[test]
    fn ui_scopes_match_the_daemon() {
        for scope in [
            "src/App.tsx",
            "a.css",
            "design/akdesign.toml",
            "ui/map.rs",
            "src/components/map.rs",
            "src/location/",
        ] {
            assert!(is_ui_scope(scope), "{scope}");
        }
        for scope in ["src/main.rs", "ui", "src/ui.rs", "home.akd.json"] {
            assert!(!is_ui_scope(scope), "{scope}");
        }
    }
}
