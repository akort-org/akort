use std::collections::HashSet;
use std::path::{Path, PathBuf};

use akort_client::{AkortStore, Command, StoreSnapshot, v1};
use gpui::Context;

use crate::session::{
    DesktopSession, ManagementView, OnboardingStep, ReceiptOutcome, classify_receipt,
};

use super::state::ui_state;

pub const RESERVED_WORKSPACE_KIND: &str = "repo_binding";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedLocalRepo {
    pub name: String,
    pub full_path: String,
    pub display_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedImportSource {
    pub label: &'static str,
    pub display_path: &'static str,
    pub icon: &'static str,
}

#[derive(Default)]
pub(super) struct EnvProjectsCache {
    pub fetched: bool,
    pub projects: Vec<v1::Project>,
    pub created_project_id: Option<String>,
    pub created_project_name: Option<String>,
    pub create_feedback: Option<(bool, String)>,
}

pub fn workspace_kind_label(kind: &str) -> &'static str {
    match kind {
        "local_repo" => "Local repository",
        "workspace" => "Workspace folder",
        RESERVED_WORKSPACE_KIND => "Imported repository",
        _ => "Workspace",
    }
}

#[cfg(test)]
pub(super) fn workspace_kind_short_label(kind: &str) -> &'static str {
    match kind {
        "local_repo" => "Local repo",
        "workspace" => "Workspace",
        RESERVED_WORKSPACE_KIND => "Imported",
        _ => "Workspace",
    }
}

pub(super) fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

pub fn discover_local_git_repos_in(
    roots: &[PathBuf],
    home: Option<&Path>,
    limit: usize,
) -> Vec<DetectedLocalRepo> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    if limit == 0 {
        return Vec::new();
    }
    let mut seen_paths: HashSet<PathBuf> = HashSet::new();
    #[cfg(unix)]
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut found = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') || !path.is_dir() || !path.join(".git").exists() {
                continue;
            }
            let canonical = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
            if !seen_paths.insert(canonical) {
                continue;
            }
            // Deduplicate Linux bind mounts (e.g. ~/projects <-> /projects) by device + inode.
            #[cfg(unix)]
            if let Ok(meta) = std::fs::metadata(&path)
                && !seen_inodes.insert((meta.dev(), meta.ino()))
            {
                continue;
            }
            let full_path = path.to_string_lossy().into_owned();
            let display_path = match home.and_then(|h| path.strip_prefix(h).ok()) {
                Some(rel) if !rel.as_os_str().is_empty() => format!("~/{}", rel.display()),
                Some(_) => "~".to_owned(),
                None => full_path.clone(),
            };
            found.push(DetectedLocalRepo {
                name: name.to_owned(),
                full_path,
                display_path,
            });
        }
    }
    found.sort_by(|a, b| {
        a.name
            .to_ascii_lowercase()
            .cmp(&b.name.to_ascii_lowercase())
            .then_with(|| a.full_path.cmp(&b.full_path))
    });
    found.truncate(limit);
    found
}

pub fn discover_local_import_sources_in(home: &Path) -> Vec<DetectedImportSource> {
    let mut sources = Vec::new();
    if home.join(".t3/userdata/statev2.sqlite").is_file() {
        sources.push(DetectedImportSource {
            label: "T3 Code",
            display_path: "~/.t3/userdata",
            icon: "layers",
        });
    }
    if home.join(".claude").is_dir() {
        sources.push(DetectedImportSource {
            label: "Claude Code",
            display_path: "~/.claude",
            icon: "code-xml",
        });
    }
    if home.join(".codex").is_dir() {
        sources.push(DetectedImportSource {
            label: "Codex CLI",
            display_path: "~/.codex",
            icon: "cpu",
        });
    }
    sources
}

pub fn cached_projects_for_env(env_id: &str) -> Vec<v1::Project> {
    ui_state()
        .lock()
        .env_projects
        .get(env_id)
        .map(|cache| cache.projects.clone())
        .unwrap_or_default()
}

pub fn cached_projects_snapshot() -> Vec<v1::Project> {
    let st = ui_state().lock();
    let mut merged = Vec::new();
    for cache in st.env_projects.values() {
        merged.extend(cache.projects.iter().cloned());
    }
    merged
}

pub fn last_created_project_id_for_env(env_id: &str) -> Option<String> {
    ui_state()
        .lock()
        .env_projects
        .get(env_id)
        .and_then(|cache| cache.created_project_id.clone())
}

pub fn last_created_project_id() -> Option<String> {
    ui_state()
        .lock()
        .env_projects
        .values()
        .find_map(|cache| cache.created_project_id.clone())
}

pub fn should_offer_create_project(snapshot: &StoreSnapshot, projects: &[v1::Project]) -> bool {
    projects.is_empty() && snapshot.missions.is_empty()
}

pub fn fresh_state_onboarding_step(
    snapshot: &StoreSnapshot,
    projects: &[v1::Project],
) -> OnboardingStep {
    if should_offer_create_project(snapshot, projects) {
        OnboardingStep::Project
    } else {
        OnboardingStep::Connect
    }
}

pub fn open_create_project_flow(session: &mut DesktopSession, cx: &mut Context<DesktopSession>) {
    session.open_management(
        Some(ManagementView::Onboarding(OnboardingStep::Project)),
        cx,
    );
}

pub fn build_create_project_command(
    store: &AkortStore,
    workspace_id: &str,
    workspace_kind: &str,
) -> Result<Command, String> {
    let id = workspace_id.trim();
    if id.is_empty() {
        return Err("Workspace name or path is required".to_owned());
    }
    let kind = workspace_kind.trim();
    let kind = if kind.is_empty() { "workspace" } else { kind };
    if kind == RESERVED_WORKSPACE_KIND {
        return Err(format!(
            "Workspace kind `{RESERVED_WORKSPACE_KIND}` is reserved for import bindings"
        ));
    }
    let scope = store.scope();
    let workspace_ref = v1::Ref {
        kind: kind.to_owned(),
        id: id.to_owned(),
        revision: 0,
        environment_id: scope.environment_id.clone(),
    };
    let meta = v1::CommandMeta {
        client_request_id: String::new(),
        target: Some(v1::Target {
            environment_id: scope.environment_id.clone(),
            ..Default::default()
        }),
        expected_revision: 0,
        device_id: scope.device_id.clone(),
    };
    Command::create_project(Some(meta), workspace_ref).map_err(|error| error.to_string())
}

fn upsert_cached_project(env_id: &str, project: v1::Project) {
    let mut st = ui_state().lock();
    let cache = st.env_projects.entry(env_id.to_owned()).or_default();
    let project_id = project.r#ref.as_ref().map(|r| r.id.clone());
    if let Some(existing) = cache
        .projects
        .iter_mut()
        .find(|p| p.r#ref.as_ref().map(|r| &r.id) == project_id.as_ref() && project_id.is_some())
    {
        *existing = project;
    } else {
        cache.projects.push(project);
    }
}

fn merge_projects_page(env_id: &str, rows: Vec<v1::Project>) {
    let mut st = ui_state().lock();
    let cache = st.env_projects.entry(env_id.to_owned()).or_default();
    cache.projects = rows;
    cache.fetched = true;
}

pub fn merge_projects_page_for_tests(env_id: &str, rows: Vec<v1::Project>) {
    merge_projects_page(env_id, rows);
}

fn spawn_projects_refresh(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let env_id = session.snapshot.environment_id.clone();
    let rpc = session
        .store
        .client()
        .list_projects(v1::ListProjectsRequest { window: None });
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        if let Ok(Ok(response)) = handle.await {
            this.update(cx, |_session, cx| {
                merge_projects_page(&env_id, response.rows);
                cx.notify();
            })
            .ok();
        }
    })
    .detach();
}

fn record_create_project_error(
    session: &mut DesktopSession,
    message: String,
    cx: &mut Context<DesktopSession>,
) {
    let env_id = session.snapshot.environment_id.clone();
    {
        let mut st = ui_state().lock();
        st.env_projects.entry(env_id).or_default().create_feedback = Some((false, message.clone()));
    }
    session.status_notice = None;
    session.last_error = Some(message.clone());
    session.push_error_toast(message, None, cx);
}

pub fn apply_create_project_receipt(
    session: &mut DesktopSession,
    workspace_id: &str,
    workspace_kind: &str,
    receipt: &v1::Receipt,
    cx: &mut Context<DesktopSession>,
) -> Result<String, String> {
    match classify_receipt("create project", receipt) {
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
            let env_id = session.snapshot.environment_id.clone();
            let id = workspace_id.trim().to_owned();
            let kind = match workspace_kind.trim() {
                "" | RESERVED_WORKSPACE_KIND => "workspace",
                other => other,
            };
            let real_ref = receipt.result.clone().filter(|r| !r.id.is_empty());
            let project_id = real_ref.as_ref().map(|r| r.id.clone()).unwrap_or_default();
            if let Some(project_ref) = real_ref {
                let project = v1::Project {
                    r#ref: Some(project_ref),
                    name: id.clone(),
                    workspace_ref: Some(v1::Ref {
                        kind: kind.to_owned(),
                        id: id.clone(),
                        revision: 0,
                        environment_id: env_id.clone(),
                    }),
                    created_at: None,
                    settings: None,
                };
                upsert_cached_project(&env_id, project);
            }
            {
                let mut st = ui_state().lock();
                let cache = st.env_projects.entry(env_id).or_default();
                cache.created_project_id = (!project_id.is_empty()).then(|| project_id.clone());
                cache.created_project_name = Some(id);
                cache.create_feedback = Some((
                    true,
                    if project_id.is_empty() {
                        "Project created".to_owned()
                    } else {
                        format!("Project created · {project_id}")
                    },
                ));
            }
            session.last_error = None;
            session.status_notice = None;
            session.push_info_toast("Project created", None, cx);
            spawn_projects_refresh(session, cx);
            cx.notify();
            Ok(project_id)
        }
        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
            record_create_project_error(session, message.clone(), cx);
            cx.notify();
            Err(message)
        }
    }
}

pub fn submit_create_project(
    session: &mut DesktopSession,
    workspace_id: &str,
    workspace_kind: &str,
    cx: &mut Context<DesktopSession>,
) -> Result<(), String> {
    let cmd = match build_create_project_command(&session.store, workspace_id, workspace_kind) {
        Ok(cmd) => cmd,
        Err(error) => {
            record_create_project_error(session, error.clone(), cx);
            cx.notify();
            return Err(error);
        }
    };
    let workspace_id = workspace_id.trim().to_owned();
    let workspace_kind = workspace_kind.trim().to_owned();
    let rpc = session.store.submit(cmd);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            match outcome {
                Ok(Ok(receipt)) => {
                    let _ = apply_create_project_receipt(
                        session,
                        &workspace_id,
                        &workspace_kind,
                        &receipt,
                        cx,
                    );
                }
                Ok(Err(error)) => {
                    record_create_project_error(session, format!("create project: {error}"), cx);
                }
                Err(join) => {
                    record_create_project_error(session, format!("create project: {join}"), cx);
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
    Ok(())
}
