//! The design gates of a mission, read as one list, and the changes after which that list is old.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::bounded::{BoundedRow, check_row, remove_row, rid, rrev, upsert};
use super::listing::{MAX_LIST_PAGES, collect_pages, with_page};
use super::{Inner, MAX_DESIGN_GATES, PagedList, State, StoreSnapshot};
use crate::sync::InterestSpec;
use crate::{ClientError, v1};

const FILE_LOCKS: &str = "file_locks";
const READ_ATTEMPTS: usize = 3;
/// Rows of all missions together; whole missions are dropped above it, never the one just listed.
const MAX_NEEDS: usize = 8 * MAX_DESIGN_GATES;
const MAX_UI_SCOPES: usize = 8;
const MAX_UI_SCOPES_BYTES: usize = 40 * 1024;

/// What a step needs of a design, as the host listed it.
#[derive(Debug, Clone, PartialEq)]
pub struct DesignGateNeed {
    pub mission_id: String,
    /// The step's write scope holds UI files.
    pub required: bool,
    /// Why the step may not start now; `None` when its design does not stop it.
    pub block: Option<v1::DesignGateBlock>,
    /// The host had no budget left to check the design files.
    pub unverified: bool,
    pub ui_scopes: Vec<String>,
    /// The design belongs to an earlier structural revision of the step.
    pub step_changed: bool,
}

/// How a read of a mission's design gates ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesignGatesRead {
    /// More steps exist than the client keeps.
    pub cut: bool,
    /// The gates kept changing during the read, so the rows are still those of the last one.
    pub stale: bool,
}

/// Which locks a snapshot load listed.
pub(super) struct LockListing<'a> {
    pub(super) spec: &'a InterestSpec,
    /// From `State::begin_refresh`, taken before the load asked for its first page.
    pub(super) generation: u64,
    /// The plan nodes of the same load.
    pub(super) nodes: &'a BTreeSet<String>,
}

fn is_refused(error: &ClientError) -> bool {
    matches!(
        error,
        ClientError::InvalidArgument(_) | ClientError::InvalidPageCut(_)
    )
}

fn admit(
    row: v1::DesignGateRow,
    mission_id: &str,
) -> Result<(String, v1::DesignGate, DesignGateNeed), ClientError> {
    let invalid = |reason: &str| ClientError::InvalidArgument(format!("design gate row: {reason}"));
    let gate = row.gate.ok_or_else(|| invalid("missing gate"))?;
    check_row(&gate)?;
    let node_id = gate.row_key().ok_or_else(|| invalid("missing step"))?;
    let target = gate.target.as_ref();
    let named = target.and_then(|target| target.mission_id.as_deref());
    if named.is_some_and(|named| !named.is_empty() && named != mission_id) {
        return Err(invalid("belongs to another mission"));
    }
    let scope_bytes: usize = row.ui_scopes.iter().map(String::len).sum();
    if row.ui_scopes.len() > MAX_UI_SCOPES || scope_bytes > MAX_UI_SCOPES_BYTES {
        return Err(invalid("too many UI scopes"));
    }
    let need = DesignGateNeed {
        mission_id: mission_id.to_owned(),
        required: row.required,
        block: akort_proto::optional_enum("block", row.block)?,
        unverified: row.unverified,
        ui_scopes: row.ui_scopes,
        step_changed: row.step_changed,
    };
    Ok((node_id, gate, need))
}

/// Drops the lowest keys outside `keep`, so that inserting `keep` never evicts one of its own rows.
fn make_room<K>(
    map: &mut Arc<BTreeMap<String, v1::DesignGate>>,
    keep: &BTreeMap<String, K>,
    max: usize,
) {
    let new = keep.keys().filter(|id| !map.contains_key(*id)).count();
    let excess = (map.len() + new).saturating_sub(max);
    if excess == 0 {
        return;
    }
    let others = map.keys().filter(|id| !keep.contains_key(*id));
    let victims: Vec<String> = others.take(excess).cloned().collect();
    for id in &victims {
        remove_row(map, id.as_str());
    }
}

fn drop_missions_above(needs: &mut BTreeMap<String, DesignGateNeed>, keep: &str, max: usize) {
    while needs.len() > max {
        let mut others = needs.values().filter(|need| need.mission_id != keep);
        let Some(victim) = others.next().map(|need| need.mission_id.clone()) else {
            return;
        };
        needs.retain(|_, need| need.mission_id != victim);
        tracing::warn!(
            code = "design_gate_needs_dropped",
            mission_id = %victim,
            max,
            "design gates of a mission dropped: the client keeps no more rows"
        );
    }
}

impl StoreSnapshot {
    pub(in crate::store) fn raise_design_gate_epoch(&mut self) {
        self.design_gate_epoch = self.design_gate_epoch.saturating_add(1);
    }

    /// A project names the folders that a design is checked in. `before` is the map from before the write.
    pub(in crate::store) fn note_projects_since(
        &mut self,
        before: &Arc<BTreeMap<String, v1::Project>>,
    ) {
        if !Arc::ptr_eq(before, &self.projects) && *before != self.projects {
            self.raise_design_gate_epoch();
        }
    }
}

impl State {
    /// Installs the locks of a snapshot load, also those that are gone: no other event reports a lock released while offline.
    pub(super) fn install_file_locks(
        &mut self,
        listing: LockListing<'_>,
        listed: Vec<v1::FileLock>,
    ) {
        let LockListing {
            spec,
            generation,
            nodes,
        } = listing;
        let unscoped = spec.is_unscoped();
        let is_old = self.is_superseded(FILE_LOCKS, generation);
        if is_old || !self.accept_listing(FILE_LOCKS, &spec.interest_id, unscoped, generation) {
            return;
        }
        let is_whole = spec.filter.is_empty()
            && !self.view.truncated_lists.contains_key(FILE_LOCKS)
            && !(unscoped && self.has_newer_scoped(FILE_LOCKS, generation));
        let listed: BTreeMap<String, v1::FileLock> = listed
            .into_iter()
            .map(|lock| {
                let id = match rid(&lock.r#ref) {
                    "" => format!("{}:{}", lock.repo_id, lock.canonical_path),
                    id => id.to_owned(),
                };
                (id, lock)
            })
            .collect();
        let before = Arc::clone(&self.view.file_locks);
        if is_whole {
            let is_covered = |lock: &v1::FileLock| unscoped || nodes.contains(&lock.holder_lane_id);
            for (id, lock) in before.iter() {
                if !listed.contains_key(id) && is_covered(lock) {
                    remove_row(&mut self.view.file_locks, id.as_str());
                }
            }
        }
        for (id, lock) in listed {
            let revision = rrev(&lock.r#ref);
            upsert(&mut self.view.file_locks, &id, revision, lock, |x| {
                rrev(&x.r#ref)
            });
        }
        if !Arc::ptr_eq(&before, &self.view.file_locks) {
            self.view.raise_design_gate_epoch();
        }
    }

    /// Installs a whole list at once; `None` when something changed since `epoch`, so that the list may be old or mixed.
    fn install_design_gates(
        &mut self,
        mission_id: &str,
        epoch: u64,
        generation: u64,
        listed: PagedList<v1::DesignGateRow>,
    ) -> Option<DesignGatesRead> {
        if self.view.design_gate_epoch != epoch {
            return None;
        }
        let PagedList { rows, complete, .. } = listed;
        let mut admitted = BTreeMap::new();
        let mut refused = false;
        for row in rows {
            let checked = admit(row, mission_id);
            match self.view.note_rejection(checked) {
                Ok((node_id, gate, need)) => {
                    admitted.insert(node_id, (gate, need));
                }
                Err(error) => {
                    refused = true;
                    tracing::warn!(
                        code = "design_gate_row_refused",
                        %error,
                        mission_id,
                        "a listed design gate is malformed and not shown"
                    );
                }
            }
        }
        let read = DesignGatesRead {
            cut: !complete || refused,
            stale: false,
        };
        // A list that was asked for later is already shown.
        if !self.accept_generation(&format!("design_gates:{mission_id}"), generation) {
            return Some(read);
        }
        make_room(&mut self.view.design_gates, &admitted, MAX_DESIGN_GATES);
        let mut needs: BTreeMap<String, DesignGateNeed> = self
            .view
            .design_gate_needs
            .iter()
            .filter(|(_, need)| need.mission_id != mission_id)
            .map(|(id, need)| (id.clone(), need.clone()))
            .collect();
        for (node_id, (gate, need)) in admitted {
            // Only lists carry needs, so a newer single read keeps its gate but not an older need.
            if self.accept_generation(&format!("design_gate:{node_id}"), generation) {
                let applied = self.view.apply_design_gate(gate);
                if let Err(error) = self.view.note_rejection(applied) {
                    tracing::warn!(code = "design_gate_row_refused", %error, %node_id, "a listed design gate was refused");
                }
            }
            needs.insert(node_id, need);
        }
        drop_missions_above(&mut needs, mission_id, MAX_NEEDS);
        if *self.view.design_gate_needs != needs {
            self.view.design_gate_needs = Arc::new(needs);
        }
        Some(read)
    }
}

impl Inner {
    pub(super) async fn read_design_gates(
        &self,
        mission_id: &str,
        target: v1::Target,
    ) -> Result<DesignGatesRead, ClientError> {
        for _ in 0..READ_ATTEMPTS {
            let (epoch, generation) = {
                let mut state = self.state.lock();
                (state.view.design_gate_epoch, state.begin_refresh())
            };
            let is_later_page_refused = AtomicBool::new(false);
            let listed = collect_pages(MAX_LIST_PAGES, MAX_DESIGN_GATES, None, |token, size| {
                let is_first = token.is_empty();
                let window = v1::Window {
                    target: Some(target.clone()),
                    ..Default::default()
                };
                let call = self.client.list_design_gates(v1::ListDesignGatesRequest {
                    window: with_page(Some(window), token, size),
                });
                let is_later_page_refused = &is_later_page_refused;
                async move {
                    let answer = call.await;
                    if !is_first && answer.as_ref().is_err_and(is_refused) {
                        is_later_page_refused.store(true, Ordering::Relaxed);
                    }
                    answer.map(|page| (page.rows, page.page))
                }
            })
            .await;
            let listed = match listed {
                Ok(listed) => listed,
                Err(error) if is_later_page_refused.load(Ordering::Relaxed) => {
                    tracing::debug!(%error, mission_id, "design gates changed between two pages; reading again");
                    continue;
                }
                Err(error) => return Err(error),
            };
            let mut state = self.state.lock();
            if let Some(read) = state.install_design_gates(mission_id, epoch, generation, listed) {
                self.publish(&mut state);
                return Ok(read);
            }
        }
        tracing::warn!(
            code = "design_gates_unsettled",
            mission_id,
            attempts = READ_ATTEMPTS,
            "design gates changed during every read; the last list stays"
        );
        Ok(DesignGatesRead {
            cut: false,
            stale: true,
        })
    }
}
