//! Attaching a design to a step: pick one, look at it, then attach exactly what was shown.

use std::path::Path;

use akort_proto::{design_file_kind, design_path_stem};
use gpui::{AppContext as _, PathPromptOptions};

use super::akdesign::{AkDesignPreviewState, AkDesignSource};
use super::design_files::suffix_of;
use super::steps::{Step, step_chip, title_of};
use super::thread_designs::Listed;
use super::*;
use akort_client::StoreSnapshot;
use akort_ui_session::workspace_links::workspace_root_for_session;

const MAX_TITLE_CHARS: usize = 40;

fn say(message: impl Into<String>, cx: &mut Context<DesktopSession>) {
    cx.default_global::<DesignInspectorUiState>().last_status = Some(message.into());
    cx.notify();
}

/// Why this design cannot be attached to any step.
pub fn refusal(source: &AkDesignSource) -> Option<String> {
    let AkDesignSource::WorkspaceFile { rel_path, .. } = source else {
        return Some("Save it in the project first".to_owned());
    };
    // The host's record takes only lower-case suffixes.
    if design_path_stem(rel_path).is_some() {
        return None;
    }
    Some(match design_file_kind(rel_path) {
        Some(kind) => format!("Rename the file to end in {} to attach it", suffix_of(kind)),
        None => "Only .akd, .akdesign and .fig files can be attached".to_owned(),
    })
}

/// The agent to ask for a new version: the step's design is in that agent's own folder, out of reach from here.
pub(super) fn agent_with_the_file(
    snapshot: &StoreSnapshot,
    node_id: &str,
    artifact: Option<&v1::DesignArtifact>,
) -> Option<String> {
    if !matches!(artifact?.source, Some(v1::design_artifact::Source::Path(_))) {
        return None;
    }
    let node = snapshot.plan_nodes.get(node_id)?;
    let worktree = node.worktree_ref.as_ref()?;
    let mission = steps::mission_of(snapshot, node_id)?;
    let shared = &snapshot.missions.get(&mission)?.target_folders;
    let is_own = worktree.kind == "worktree"
        && Path::new(&worktree.id).is_absolute()
        && !shared.contains(&worktree.id);
    (is_own && !node.owner.is_empty()).then(|| node.owner.clone())
}

pub(super) fn ask_agent(
    session: &mut DesktopSession,
    agent_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    if !session.open_agent_inline_by_id(agent_id, cx) {
        tracing::warn!(
            code = "design_agent_chat_missing",
            agent_id,
            "the agent of this step has no chat to open"
        );
        say("The chat of this step's agent could not be found", cx);
    }
}

/// Opens the panel that offers designs for `node_id`.
pub(super) fn begin(node_id: &str, cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.attach_to = Some(node_id.to_owned());
    ui.feedback_mode = None;
    ui.last_status = None;
    cx.notify();
}

fn cancel(cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    ui.attach_to = None;
    ui.choosing_file = None;
    cx.notify();
}

/// Opens the file of `artifact` as it is now; a link has no bytes to look at, so it is attached as shown.
pub(super) fn begin_again(
    session: &mut DesktopSession,
    node_id: &str,
    artifact: Option<&v1::DesignArtifact>,
    cx: &mut Context<DesktopSession>,
) {
    use v1::design_artifact::Source;
    match artifact.and_then(|artifact| artifact.source.as_ref().map(|source| (artifact, source))) {
        Some((_, Source::Path(path))) => {
            begin(node_id, cx);
            let source = AkDesignSource::WorkspaceFile {
                project_id: String::new(),
                rel_path: path.clone(),
            };
            open_akdesign_source(session, source, cx);
        }
        Some((artifact, Source::ExternalRef(link))) => {
            let digest = &artifact.content_digest;
            if let Err(reason) = decision::trigger_attach_link(session, node_id, link, digest, cx) {
                say(reason, cx);
            }
        }
        None => begin(node_id, cx),
    }
}

/// The path of `file` inside `root`, with links in both resolved.
fn path_in_project(root: &Path, file: &Path) -> Result<String, String> {
    let resolve = |path: &Path| {
        path.canonicalize().map_err(|error| {
            tracing::warn!(code = "design_path_unreadable", path = %path.display(), %error, "a picked design cannot be found");
            format!("{} cannot be opened: {error}", path.display())
        })
    };
    let (root, file) = (resolve(root)?, resolve(file)?);
    let inside = file
        .strip_prefix(&root)
        .map_err(|_| "Pick a file inside the project folder of this thread".to_owned())?;
    let parts: Option<Vec<&str>> = inside
        .components()
        .map(|part| part.as_os_str().to_str())
        .collect();
    let parts = parts.ok_or("The name of this file cannot be used")?;
    Ok(parts.join("/"))
}

fn choose_file(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let Some(node_id) = cx
        .default_global::<DesignInspectorUiState>()
        .attach_to
        .clone()
    else {
        return;
    };
    let Some(root) = workspace_root_for_session(session, cx) else {
        tracing::warn!(
            code = "design_attach_without_folder",
            "no project folder to pick a design from"
        );
        say("This thread has no project folder to pick from", cx);
        return;
    };
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: Some("Look at this design".into()),
    });
    let choosing = cx.spawn(async move |this, cx| {
        let answer = match picked.await {
            Ok(Ok(paths)) => Ok(paths.and_then(|paths| paths.into_iter().next())),
            Ok(Err(error)) => Err(error.to_string()),
            Err(gone) => Err(gone.to_string()),
        };
        let found = match answer {
            Ok(None) => return,
            Ok(Some(file)) => {
                let check = cx.background_spawn(async move { path_in_project(&root, &file) });
                check.await
            }
            Err(error) => {
                tracing::warn!(code = "file_picker_failed", %error, "no design could be picked");
                Err(format!(
                    "The file picker could not open ({error}). Name the file in the chat instead"
                ))
            }
        };
        this.update(cx, |session, cx| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            if ui.attach_to.as_deref() == Some(&*node_id) {
                look_at(session, found, cx);
            }
        })
        .ok();
    });
    cx.default_global::<DesignInspectorUiState>().choosing_file = Some(choosing);
}

fn look_at(
    session: &DesktopSession,
    found: Result<String, String>,
    cx: &mut Context<DesktopSession>,
) {
    let source = found.and_then(|rel_path| {
        let source = AkDesignSource::WorkspaceFile {
            project_id: String::new(),
            rel_path,
        };
        match refusal(&source) {
            Some(reason) => Err(reason),
            None => Ok(source),
        }
    });
    match source {
        Ok(source) => open_akdesign_source(session, source, cx),
        Err(reason) => say(reason, cx),
    }
}

fn offered_design(
    index: usize,
    source: &Arc<AkDesignSource>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let id = format!("design-attach-pick-{index}");
    let element_id = SharedString::from(id.clone());
    let button = match refusal(source) {
        Some(reason) => components::disabled_cta(element_id, "Look at it", reason),
        None => {
            let opened = Arc::clone(source);
            components::secondary_button(element_id, "Look at it").on_click(cx.listener(
                move |session, _: &ClickEvent, _, cx| {
                    open_akdesign_source(session, (*opened).clone(), cx);
                },
            ))
        }
    };
    let title = source.display_title();
    let note = refusal(source).map(|reason| quiet(reason, bump).truncate());
    row(8.0)
        .child(components::icon("drafting-compass", 12.0, theme::MUTED))
        .child(
            col(2.0)
                .flex_1()
                .child(
                    components::text(theme::size::CHROME_SMALL + bump, theme::BODY, title)
                        .truncate(),
                )
                .children(note),
        )
        .child(button.flex_none().debug_selector(move || id))
}

/// The designs that `node_id` can get, while the owner is picking one for it.
pub(super) fn render_panel(
    node_id: &str,
    thread: &Listed,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<gpui::Div> {
    let picks_for = cx
        .default_global::<DesignInspectorUiState>()
        .attach_to
        .clone();
    if picks_for.as_deref() != Some(node_id) {
        return None;
    }
    let mut offered = Vec::new();
    for (index, source) in thread.designs.iter().enumerate() {
        offered.push(offered_design(index, source, bump, cx));
    }
    let heading = if offered.is_empty() {
        "This thread names no design yet. Choose a file from the project."
    } else {
        "Designs from this thread"
    };
    let choose = components::secondary_button("design-attach-file", "Choose a file")
        .debug_selector(|| "design-attach-file".to_owned())
        .on_click(cx.listener(|session, _: &ClickEvent, _, cx| choose_file(session, cx)));
    let close = components::ghost_button("design-attach-cancel", "Cancel")
        .debug_selector(|| "design-attach-cancel".to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cancel(cx)));
    let list = (!offered.is_empty()).then(|| {
        col(6.0)
            .id("design-attach-offers")
            .max_h(px(168.0))
            .overflow_y_scroll()
            .children(offered)
    });
    Some(
        col(8.0)
            .debug_selector(|| "design-attach-panel".to_owned())
            .child(components::text(
                theme::size::CHROME_SMALL + bump,
                theme::BODY,
                heading,
            ))
            .children(list)
            .child(row(8.0).justify_end().child(close).child(choose)),
    )
}

fn short_title(snapshot: &StoreSnapshot, node_id: &str) -> String {
    let title = title_of(snapshot, node_id);
    match title.char_indices().nth(MAX_TITLE_CHARS) {
        Some((end, _)) => format!("{}…", &title[..end]),
        None => title,
    }
}

/// The file and the digest of the bytes on screen, or why nothing can be attached.
fn shown_file(
    session: &DesktopSession,
    state: &AkDesignPreviewState,
) -> Result<(String, String), String> {
    let source = state.source().ok_or("Open a design first")?;
    if let Some(reason) = refusal(source) {
        return Err(reason);
    }
    let is_here = state.scope().is_some_and(|scope| {
        !scope.mission_id.is_empty() && scope.mission_id == session.active_mission_id
    });
    if !is_here {
        return Err("Open the thread of this design to attach it".to_owned());
    }
    match (source, state) {
        (
            AkDesignSource::WorkspaceFile { rel_path, .. },
            AkDesignPreviewState::Ready {
                design: Ok(design), ..
            },
        ) => Ok((rel_path.clone(), design.sha256().to_owned())),
        (
            _,
            AkDesignPreviewState::Ready {
                design: Err(problem),
                ..
            },
        ) => Err(problem.heading().to_owned()),
        (_, AkDesignPreviewState::Unavailable { .. } | AkDesignPreviewState::Error { .. }) => {
            Err("The preview must open first".to_owned())
        }
        _ => Err("Wait for the preview to open".to_owned()),
    }
}

/// What a preview offers so that its design gets to a step.
pub(super) fn render_preview_actions(
    session: &DesktopSession,
    state: &AkDesignPreviewState,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    let id = "akdesign-attach";
    let selector = move || id.to_owned();
    let step = cx
        .default_global::<DesignInspectorUiState>()
        .attach_to
        .clone();
    let file = shown_file(session, state);
    let Some(node_id) = step else {
        let label = "Attach to a step";
        // Loading is no reason to wait with the choice of a step.
        let refused = state.source().and_then(refusal);
        let button = match (refused, file) {
            (Some(reason), _) => components::disabled_cta(id, label, reason),
            (None, Err(reason)) if !matches!(state, AkDesignPreviewState::Loading { .. }) => {
                components::disabled_cta(id, label, reason)
            }
            _ => components::secondary_button(id, label).on_click(cx.listener(
                |_, _: &ClickEvent, _, cx| {
                    let ui = cx.default_global::<DesignInspectorUiState>();
                    ui.choosing_step = !ui.choosing_step;
                    cx.notify();
                },
            )),
        };
        return vec![button.debug_selector(selector).into_any_element()];
    };
    let retry = decision::retry_of(&node_id, cx)
        .map(|retry| receipt::retry_button("akdesign-attach-retry", retry, cx).into_any_element());
    let another = components::ghost_button("akdesign-attach-other", "Another step")
        .debug_selector(|| "akdesign-attach-other".to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            ui.attach_to = None;
            ui.choosing_step = true;
            cx.notify();
        }));
    let label = format!("Attach to {}", short_title(&session.snapshot, &node_id));
    let sending = decision::sending_block(&node_id, cx).map(str::to_owned);
    let button = match (sending, file) {
        (Some(reason), _) | (None, Err(reason)) => components::disabled_cta(id, label, reason),
        (None, Ok((path, sha256))) => components::primary_button(id, label).on_click(cx.listener(
            move |session, _: &ClickEvent, _, cx| {
                if let Err(reason) = trigger_attach(session, &node_id, &path, &sha256, cx) {
                    say(reason, cx);
                }
            },
        )),
    };
    let button = button.debug_selector(selector).into_any_element();
    let another = another.into_any_element();
    retry.into_iter().chain([another, button]).collect()
}

/// The steps that the previewed design can go to, once the owner asked for them.
pub(super) fn render_step_picker(
    steps: &[Step],
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<gpui::Div> {
    let ui = cx.default_global::<DesignInspectorUiState>();
    if !ui.choosing_step || ui.attach_to.is_some() {
        return None;
    }
    let mut chips = Vec::new();
    for step in steps {
        let pick = |node_id: &str, cx: &mut Context<DesktopSession>| {
            let ui = cx.default_global::<DesignInspectorUiState>();
            ui.attach_to = Some(node_id.to_owned());
            ui.choosing_step = false;
            cx.notify();
        };
        let id = format!("akdesign-step-{}", step.node_id);
        chips.push(step_chip(id, step, false, pick, cx));
    }
    let heading = if chips.is_empty() {
        "No step needs a design. Open a step from the plan to attach one to it."
    } else {
        "Which step is this design for?"
    };
    let list = (!chips.is_empty()).then(|| {
        row(6.0)
            .id("akdesign-steps")
            .flex_wrap()
            .max_h(px(96.0))
            .overflow_y_scroll()
            .children(chips)
    });
    Some(col(6.0).child(quiet(heading, bump)).children(list))
}

/// The host took the design: brings the step on screen, unless the owner is already somewhere else.
pub(super) fn show_attached(node_id: &str, path: &str, cx: &mut Context<DesktopSession>) {
    let ui = cx.default_global::<DesignInspectorUiState>();
    let is_shown = matches!(
        ui.akdesign_source(),
        Some(AkDesignSource::WorkspaceFile { rel_path, .. }) if rel_path == path
    );
    if ui.attach_to.as_deref() != Some(node_id) {
        return;
    }
    if is_shown {
        select_node(Some(node_id.to_owned()), cx);
    } else if ui.akdesign_source().is_none() {
        ui.attach_to = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(rel_path: &str) -> AkDesignSource {
        AkDesignSource::WorkspaceFile {
            project_id: String::new(),
            rel_path: rel_path.to_owned(),
        }
    }

    #[test]
    fn only_project_files_with_a_lower_case_suffix_can_be_attached() {
        for path in ["ui/Hero.akd", "a.akdesign", "a.fig"] {
            assert_eq!(refusal(&file(path)), None, "{path}");
        }
        let rename = "Rename the file to end in .akd to attach it";
        assert_eq!(refusal(&file("ui/Hero.AKD")).as_deref(), Some(rename));
        assert!(refusal(&file("notes.md")).is_some_and(|reason| reason.starts_with("Only")));
        let inline = AkDesignSource::Inline {
            title: "Hero".to_owned(),
            source: "design \"Hero\" version=1 {}".to_owned(),
            pill: ".akd",
        };
        let reason = refusal(&inline);
        assert_eq!(reason.as_deref(), Some("Save it in the project first"));
    }

    #[cfg(unix)]
    #[test]
    fn a_picked_file_must_lie_in_the_project_even_through_a_link() {
        let base = std::env::temp_dir().join(format!("akort-attach-{}", std::process::id()));
        let (project, outside) = (base.join("project"), base.join("outside"));
        std::fs::create_dir_all(project.join("ui")).expect("a project folder");
        std::fs::create_dir_all(&outside).expect("a folder beside it");
        std::fs::write(project.join("ui/a.akd"), "a").expect("a design");
        std::fs::write(outside.join("b.akd"), "b").expect("another design");
        std::os::unix::fs::symlink(&project, base.join("link")).expect("a link to the project");
        std::os::unix::fs::symlink(outside.join("b.akd"), project.join("c.akd")).expect("a link");

        let found = path_in_project(&base.join("link"), &project.join("ui/a.akd"));
        assert_eq!(found.as_deref(), Ok("ui/a.akd"));
        for file in [outside.join("b.akd"), project.join("c.akd")] {
            let refused = path_in_project(&project, &file).expect_err("it lies outside");
            assert!(refused.contains("inside the project folder"), "{refused}");
        }
        assert!(path_in_project(&project, &project.join("missing.akd")).is_err());
        std::fs::remove_dir_all(&base).expect("the folders go");
    }
}
