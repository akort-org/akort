//! PR collection refresh and hunk body caches.

use super::*;

#[derive(Default)]
pub(super) struct HunkBodyCache {
    entries: HashMap<HunkBodyKey, HunkBodyState>,
    order: VecDeque<HunkBodyKey>,
    in_flight: HashSet<HunkBodyKey>,
    total_bytes: usize,
}

impl HunkBodyCache {
    fn entry_bytes(state: &HunkBodyState) -> usize {
        match state {
            HunkBodyState::Ready(body) => body.len(),
            HunkBodyState::Unavailable(reason) => reason.len(),
            HunkBodyState::Loading => 0,
        }
    }

    fn insert(&mut self, key: HunkBodyKey, state: HunkBodyState) {
        let added = Self::entry_bytes(&state);
        if let Some(prev) = self.entries.insert(key.clone(), state) {
            self.total_bytes = self.total_bytes.saturating_sub(Self::entry_bytes(&prev));
        }
        self.total_bytes = self.total_bytes.saturating_add(added);
        if let Some(pos) = self.order.iter().position(|k| k == &key) {
            self.order.remove(pos);
        }
        self.order.push_back(key);
        while self.entries.len() > MAX_CACHED_HUNK_BODIES
            || self.total_bytes > MAX_TOTAL_HUNK_CACHE_BYTES
        {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            if let Some(prev) = self.entries.remove(&evicted) {
                self.total_bytes = self.total_bytes.saturating_sub(Self::entry_bytes(&prev));
            }
        }
    }

    pub(super) fn clear_unavailable_for_env(&mut self, env_id: &str) {
        let mut removed = Vec::new();
        for (k, state) in &self.entries {
            if k.0 == env_id && matches!(state, HunkBodyState::Unavailable(_)) {
                removed.push(k.clone());
            }
        }
        for key in removed {
            if let Some(prev) = self.entries.remove(&key) {
                self.total_bytes = self.total_bytes.saturating_sub(Self::entry_bytes(&prev));
            }
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        }
    }

    fn cached_state(&self, env_id: &str, hunk: &v1::Hunk) -> Option<HunkBodyState> {
        let key = hunk_body_key(env_id, hunk)?;
        if let Some(state) = self.entries.get(&key) {
            return Some(state.clone());
        }
        self.in_flight
            .contains(&key)
            .then_some(HunkBodyState::Loading)
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct PrDrawerSelection {
    pub(super) file_id: Option<String>,
    pub(super) hunk_id: Option<String>,
    pub(super) line_range: Option<(u32, u32)>,
}

#[derive(Default)]
pub(super) struct PrUiLocalState {
    pub(super) drawer: HashMap<(String, String), PrDrawerSelection>,
    pub(super) replying_thread: HashMap<(String, String), String>,
    pub(super) pending_thread_ops: HashSet<(String, String)>,
    /// Switcher scroll per window, with the PR it last revealed.
    pub(super) switcher: HashMap<Option<gpui::EntityId>, (gpui::ScrollHandle, String)>,
}

type PrGuideCache = HashMap<(String, String), (String, bool)>;
type LaneInspectionCache = HashMap<(String, String), (String, u64, u64)>;
type LaneGateCache = HashMap<(String, String), (String, u64)>;
type LaneAttestationCache = HashMap<(String, String), Option<v1::LaneAttestation>>;

#[derive(Default)]
pub(super) struct PrFetchState {
    pub(super) collections: CollectionRefreshCache,
    pub(super) hunk_bodies: HunkBodyCache,
    pub(super) ui_local: PrUiLocalState,
    pub(super) fetched_lane_gates: LaneGateCache,
    fetched_pr_guides: PrGuideCache,
    lane_inspections: LaneAttestationCache,
    fetched_lane_inspections: LaneInspectionCache,
}

impl Global for PrFetchState {}

impl PrFetchState {
    pub(super) fn should_fetch_pr_guide(
        &self,
        env_id: &str,
        pr_id: &str,
        head_sha: &str,
        has_guide: bool,
        is_stale: bool,
    ) -> bool {
        if pr_id.is_empty() || (has_guide && !is_stale) {
            return false;
        }
        let key = (env_id.to_owned(), pr_id.to_owned());
        self.fetched_pr_guides
            .get(&key)
            .is_none_or(|cached| cached != &(head_sha.to_owned(), is_stale))
    }

    pub(super) fn claim_pr_guide_fetch(
        &mut self,
        env_id: &str,
        pr_id: &str,
        head_sha: &str,
        is_stale: bool,
    ) -> bool {
        if pr_id.is_empty() {
            return false;
        }
        let key = (env_id.to_owned(), pr_id.to_owned());
        let value = (head_sha.to_owned(), is_stale);
        if self.fetched_pr_guides.get(&key) == Some(&value) {
            return false;
        }
        self.fetched_pr_guides.insert(key, value);
        true
    }

    pub(super) fn release_pr_guide_fetch(
        &mut self,
        env_id: &str,
        pr_id: &str,
        head_sha: &str,
        is_stale: bool,
    ) {
        let key = (env_id.to_owned(), pr_id.to_owned());
        let value = (head_sha.to_owned(), is_stale);
        if self.fetched_pr_guides.get(&key) == Some(&value) {
            self.fetched_pr_guides.remove(&key);
        }
    }

    pub(super) fn should_fetch_lane_inspection(
        &self,
        env_id: &str,
        lane_id: &str,
        head_sha: &str,
        node_revision: u64,
        evidence_revision: u64,
    ) -> bool {
        if lane_id.is_empty() {
            return false;
        }
        let key = (env_id.to_owned(), lane_id.to_owned());
        let value = (head_sha.to_owned(), node_revision, evidence_revision);
        self.fetched_lane_inspections
            .get(&key)
            .is_none_or(|cached| cached != &value)
    }

    pub(super) fn claim_lane_inspection_fetch(
        &mut self,
        env_id: &str,
        lane_id: &str,
        head_sha: &str,
        node_revision: u64,
        evidence_revision: u64,
    ) -> bool {
        if lane_id.is_empty() {
            return false;
        }
        let key = (env_id.to_owned(), lane_id.to_owned());
        let value = (head_sha.to_owned(), node_revision, evidence_revision);
        if self.fetched_lane_inspections.get(&key) == Some(&value) {
            return false;
        }
        self.fetched_lane_inspections.insert(key, value);
        true
    }

    pub(super) fn release_lane_inspection_fetch(
        &mut self,
        env_id: &str,
        lane_id: &str,
        head_sha: &str,
        node_revision: u64,
        evidence_revision: u64,
    ) {
        let key = (env_id.to_owned(), lane_id.to_owned());
        let value = (head_sha.to_owned(), node_revision, evidence_revision);
        if self.fetched_lane_inspections.get(&key) == Some(&value) {
            self.fetched_lane_inspections.remove(&key);
        }
    }

    pub(super) fn cached_lane_attestation(
        &self,
        env_id: &str,
        lane_id: &str,
    ) -> Option<v1::LaneAttestation> {
        self.lane_inspections
            .get(&(env_id.to_owned(), lane_id.to_owned()))
            .cloned()
            .flatten()
    }

    pub(super) fn record_lane_attestation(
        &mut self,
        env_id: &str,
        lane_id: &str,
        attestation: Option<v1::LaneAttestation>,
    ) {
        self.lane_inspections
            .insert((env_id.to_owned(), lane_id.to_owned()), attestation);
    }
}

fn hunk_body_key(env_id: &str, hunk: &v1::Hunk) -> Option<HunkBodyKey> {
    let body_ref = hunk.body_ref.as_ref()?;
    let ref_id = body_ref.id.trim();
    if ref_id.is_empty() {
        return None;
    }
    let hunk_id = hunk
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty())
        .unwrap_or_else(|| format!("{}:{}", hunk.file_id, hunk.ordinal));
    Some((
        env_id.to_owned(),
        hunk_id,
        body_ref.kind.clone(),
        ref_id.to_owned(),
        body_ref.revision,
    ))
}

pub fn cached_hunk_body_state(cx: &App, env_id: &str, hunk: &v1::Hunk) -> Option<HunkBodyState> {
    cx.try_global::<PrFetchState>()
        .and_then(|state| state.hunk_bodies.cached_state(env_id, hunk))
}

pub fn set_drawer_selection_for_tests(
    cx: &mut App,
    env_id: &str,
    pr_id: &str,
    file_id: Option<String>,
    hunk_id: Option<String>,
    line_range: Option<(u32, u32)>,
) {
    cx.default_global::<PrFetchState>().ui_local.drawer.insert(
        (env_id.to_owned(), pr_id.to_owned()),
        PrDrawerSelection {
            file_id,
            hunk_id,
            line_range,
        },
    );
}

pub(super) fn pr_checks_fingerprint(pr: &v1::PullRequest) -> String {
    let pr_rev = pr.r#ref.as_ref().map_or(0, |r| r.revision);
    format!("{}:{pr_rev}", pr.head_sha)
}

pub(super) fn pr_threads_fingerprint(pr: &v1::PullRequest) -> String {
    let pr_rev = pr.r#ref.as_ref().map_or(0, |r| r.revision);
    format!("{}:{pr_rev}:{}", pr.head_sha, pr.unresolved_count)
}

pub(super) fn pr_changes_fingerprint(pr: &v1::PullRequest) -> String {
    let pr_rev = pr.r#ref.as_ref().map_or(0, |r| r.revision);
    format!("{}:{pr_rev}", pr.head_sha)
}

pub(super) fn file_hunks_fingerprint(file: &v1::ChangedFile) -> String {
    let file_rev = file.r#ref.as_ref().map_or(0, |r| r.revision);
    format!("{file_rev}:{}", file.hunk_count)
}

pub(super) fn spawn_pr_collection_refresh(
    session: &DesktopSession,
    kind: PrCollectionKind,
    scope_id: &str,
    fingerprint: &str,
    cx: &mut Context<DesktopSession>,
) {
    let env_id = session.snapshot.environment_id.clone();
    if !cx
        .default_global::<PrFetchState>()
        .collections
        .claim(&env_id, kind, scope_id, fingerprint)
    {
        return;
    }
    let scope_key = scope_id.to_owned();
    let fp = fingerprint.to_owned();
    let store = session.store.clone();
    let handle = session.rt.spawn(async move {
        match kind {
            PrCollectionKind::Checks => store.pr_checks(&scope_key).await.map(|_| ()),
            PrCollectionKind::Threads => store.pr_threads(&scope_key).await.map(|_| ()),
            PrCollectionKind::Changes => store.pr_changes(&scope_key).await.map(|_| ()),
            PrCollectionKind::Hunks => store.pr_hunks(&scope_key).await.map(|_| ()),
        }
    });
    let scope_after = scope_id.to_owned();
    cx.spawn(async move |this, cx| {
        let succeeded = matches!(handle.await, Ok(Ok(())));
        let rerun = cx.update(|cx| {
            cx.default_global::<PrFetchState>().collections.complete(
                &env_id,
                kind,
                &scope_after,
                &fp,
                succeeded,
            )
        });
        let _ = this.update(cx, |session, cx| {
            if rerun {
                let next_fp = match kind {
                    PrCollectionKind::Checks => session
                        .snapshot
                        .prs
                        .get(&scope_after)
                        .map(pr_checks_fingerprint)
                        .unwrap_or_else(|| fp.clone()),
                    PrCollectionKind::Threads => session
                        .snapshot
                        .prs
                        .get(&scope_after)
                        .map(pr_threads_fingerprint)
                        .unwrap_or_else(|| fp.clone()),
                    PrCollectionKind::Changes => session
                        .snapshot
                        .prs
                        .get(&scope_after)
                        .map(pr_changes_fingerprint)
                        .unwrap_or_else(|| fp.clone()),
                    PrCollectionKind::Hunks => session
                        .snapshot
                        .pr_changes
                        .get(&scope_after)
                        .map(file_hunks_fingerprint)
                        .unwrap_or_else(|| fp.clone()),
                };
                spawn_pr_collection_refresh(session, kind, &scope_after, &next_fp, cx);
            }
            cx.notify();
        });
    })
    .detach();
}

pub(super) fn request_manual_pr_collection_refresh(
    session: &DesktopSession,
    kind: PrCollectionKind,
    scope_id: &str,
    fingerprint: &str,
    cx: &mut Context<DesktopSession>,
) {
    if scope_id.is_empty() {
        return;
    }
    cx.default_global::<PrFetchState>().collections.mark_dirty(
        &session.snapshot.environment_id,
        kind,
        scope_id,
    );
    spawn_pr_collection_refresh(session, kind, scope_id, fingerprint, cx);
}

fn canonical_sha256_hex(digest: &str) -> Option<&str> {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest).trim();
    (hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(hex)
}

async fn lookup_artifact_sha256(
    client: &std::sync::Arc<dyn akort_client::AkortClient>,
    target: &v1::Target,
    artifact_id: &str,
) -> Option<String> {
    let mut page_token = String::new();
    for _ in 0..MAX_ARTIFACT_LOOKUP_PAGES {
        let req = v1::ListArtifactsRequest {
            window: Some(v1::Window {
                target: Some(target.clone()),
                page: Some(v1::PageRequest {
                    page_size: 200,
                    page_token: page_token.clone(),
                }),
                ..Default::default()
            }),
        };
        let Ok(resp) = client.list_artifacts(req).await else {
            return None;
        };
        if let Some(artifact) = resp
            .rows
            .iter()
            .find(|a| a.r#ref.as_ref().is_some_and(|r| r.id == artifact_id))
        {
            return canonical_sha256_hex(&artifact.digest).map(str::to_owned);
        }
        let next = resp
            .page
            .as_ref()
            .filter(|p| p.has_more && !p.next_page_token.is_empty());
        let Some(next) = next else {
            break;
        };
        if next.next_page_token == page_token {
            break;
        }
        page_token = next.next_page_token.clone();
    }
    None
}

async fn collect_hunk_artifact_stream(
    mut stream: akort_client::ArtifactStream,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    while let Some(item) = stream.next().await {
        let chunk = item.map_err(|err| err.to_string())?;
        let total = usize::try_from(chunk.total_bytes).unwrap_or(usize::MAX);
        if total > max_bytes {
            return Err(format!("Hunk diff exceeds {max_bytes}-byte display cap"));
        }
        let next_len = buf.len().saturating_add(chunk.data.len());
        if next_len > max_bytes {
            return Err(format!("Hunk diff exceeds {max_bytes}-byte display cap"));
        }
        buf.extend_from_slice(&chunk.data);
        if chunk.final_chunk {
            break;
        }
    }
    Ok(buf)
}

async fn collect_hunk_chunks(
    client: &std::sync::Arc<dyn akort_client::AkortClient>,
    target: &v1::Target,
    body_ref: &v1::Ref,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut chunks = Vec::new();
    let mut page_token = String::new();
    for _ in 0..MAX_CHUNK_PAGES {
        let req = v1::ListChunksRequest {
            window: Some(v1::Window {
                target: Some(target.clone()),
                page: Some(v1::PageRequest {
                    page_size: 64,
                    page_token: page_token.clone(),
                }),
                ..Default::default()
            }),
            source: Some(body_ref.clone()),
        };
        let resp = client.list_chunks(req).await.map_err(|e| e.to_string())?;
        chunks.extend(resp.rows);
        let next = resp
            .page
            .as_ref()
            .filter(|p| p.has_more && !p.next_page_token.is_empty());
        let Some(next) = next else {
            break;
        };
        if next.next_page_token == page_token {
            break;
        }
        page_token = next.next_page_token.clone();
    }
    chunks.sort_by_key(|c| c.ordinal);
    let mut bytes = Vec::new();
    for chunk in chunks {
        let next_len = bytes.len().saturating_add(chunk.data.len());
        if next_len > max_bytes {
            return Err(format!("Hunk diff exceeds {max_bytes}-byte display cap"));
        }
        bytes.extend_from_slice(&chunk.data);
    }
    Ok(bytes)
}

pub fn ensure_hunk_body_fetched(
    session: &DesktopSession,
    hunk: &v1::Hunk,
    cx: &mut Context<DesktopSession>,
) -> HunkBodyState {
    let Some(body_ref) = hunk.body_ref.as_ref() else {
        return HunkBodyState::Unavailable("No patch body attached to this hunk.".to_owned());
    };
    let env_id = session.snapshot.environment_id.clone();
    let Some(key) = hunk_body_key(&env_id, hunk) else {
        return HunkBodyState::Unavailable("No patch body attached to this hunk.".to_owned());
    };
    {
        let cache = &mut cx.default_global::<PrFetchState>().hunk_bodies;
        if let Some(state) = cache.entries.get(&key) {
            return state.clone();
        }
        if cache.in_flight.contains(&key) {
            return HunkBodyState::Loading;
        }
        cache.in_flight.insert(key.clone());
    }
    let body_ref = body_ref.clone();
    let target = v1::Target {
        environment_id: if body_ref.environment_id.is_empty() {
            env_id
        } else {
            body_ref.environment_id.clone()
        },
        entity_id: Some(body_ref.id.clone()),
        ..Default::default()
    };
    let client = session.store.client();
    let lookup_client = client.clone();
    let lookup_target = target.clone();
    let lookup_id = body_ref.id.clone();
    let lookup_handle = session.rt.spawn(async move {
        lookup_artifact_sha256(&lookup_client, &lookup_target, &lookup_id).await
    });
    let rt = session.rt.clone();
    cx.spawn(async move |this, cx| {
        let state = match lookup_handle.await {
            Ok(Some(expected_sha)) => {
                let rpc = this
                    .read_with(cx, |session, _| {
                        session.fetch_artifact(target.clone(), &body_ref.id, &expected_sha)
                    })
                    .ok();
                match rpc {
                    Some(rpc) => match rt
                        .spawn(async move {
                            let stream = rpc.await.map_err(|err| {
                                format!("Could not load hunk diff artifact: {err}")
                            })?;
                            collect_hunk_artifact_stream(stream, MAX_HUNK_BODY_BYTES).await
                        })
                        .await
                    {
                        Ok(Ok(bytes)) if !bytes.is_empty() => {
                            HunkBodyState::Ready(String::from_utf8_lossy(&bytes).into_owned())
                        }
                        Ok(Ok(_)) => {
                            HunkBodyState::Unavailable("Hunk patch body is empty.".to_owned())
                        }
                        Ok(Err(reason)) => HunkBodyState::Unavailable(reason),
                        Err(err) => {
                            HunkBodyState::Unavailable(format!("Hunk fetch task failed: {err}"))
                        }
                    },
                    None => {
                        HunkBodyState::Unavailable("Session closed during hunk fetch.".to_owned())
                    }
                }
            }
            Ok(None) => match rt
                .spawn(async move {
                    collect_hunk_chunks(&client, &target, &body_ref, MAX_HUNK_BODY_BYTES).await
                })
                .await
            {
                Ok(Ok(bytes)) if !bytes.is_empty() => {
                    HunkBodyState::Ready(String::from_utf8_lossy(&bytes).into_owned())
                }
                Ok(Ok(_)) => HunkBodyState::Unavailable("Hunk patch body is empty.".to_owned()),
                _ => HunkBodyState::Unavailable(
                    "Patch body not available from backend for this hunk.".to_owned(),
                ),
            },
            Err(err) => HunkBodyState::Unavailable(format!("Hunk lookup task failed: {err}")),
        };
        cx.update(|cx| {
            let cache = &mut cx.default_global::<PrFetchState>().hunk_bodies;
            cache.in_flight.remove(&key);
            cache.insert(key, state);
        });
        let _ = this.update(cx, |_, cx| cx.notify());
    })
    .detach();
    HunkBodyState::Loading
}
