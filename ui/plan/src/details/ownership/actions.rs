//! The owner's ways to free a grant's files and to give a lane another file.

use akort_client::Command;

use super::super::live::{self, Ownership};
use super::*;

/// One grant as shown. The host frees all its files at once, and refuses when `version` is no longer the lane's.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Grant {
    grant_ref: v1::Ref,
    lane_id: String,
    repo_id: String,
    version: u64,
    files: Vec<(String, u64)>,
}

impl Grant {
    /// `None` when the locks name no grant, which leaves nothing to release. `version` is the lane's from before the files were read.
    pub(super) fn of(locks: &[&v1::FileLock], version: u64) -> Option<Self> {
        let first = locks.first()?;
        let grant = first.grant_ref.as_ref().filter(|r| !r.id.is_empty())?;
        Some(Self {
            grant_ref: grant.clone(),
            lane_id: first.holder_lane_id.clone(),
            repo_id: first.repo_id.clone(),
            version,
            files: locks
                .iter()
                .map(|lock| (lock.canonical_path.clone(), lock.ownership_version))
                .collect(),
        })
    }
}

#[derive(Default)]
struct OwnershipUi {
    /// The release awaiting its second click, for the grant exactly as it was shown.
    armed: Option<Grant>,
    /// The lane whose add-a-file form is open.
    adding_to: Option<String>,
    /// Validation message shown inside the add-a-file form.
    input_error: Option<&'static str>,
}

impl Global for OwnershipUi {}

fn buttons() -> gpui::Div {
    div().flex().flex_row().flex_wrap().gap(px(8.0))
}

fn cancel(id: &'static str, cx: &mut Context<DesktopSession>) -> AnyElement {
    components::ghost_button(id, "Cancel")
        .debug_selector(move || id.to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            *cx.default_global::<OwnershipUi>() = OwnershipUi::default();
            cx.notify();
        }))
        .into_any_element()
}

fn panel(text: String, bump: f32) -> gpui::Div {
    components::sub_card()
        .gap(px(10.0))
        .p(px(12.0))
        .child(components::text(
            theme::size::CHROME_SMALL + bump,
            theme::BODY,
            text,
        ))
}

fn sending(bump: f32) -> gpui::Div {
    components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, "Sending…")
}

fn release_key(grant_id: &str) -> String {
    format!("release:{grant_id}")
}

fn add_file_key(lane_id: &str) -> String {
    format!("add-file:{lane_id}")
}

pub(super) fn release(
    grant: &Grant,
    holder: &str,
    busy: Option<&str>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    if busy == Some(release_key(&grant.grant_ref.id).as_str()) {
        return sending(bump);
    }
    if busy.is_some() {
        return div();
    }
    let sent = grant.clone();
    if cx.default_global::<OwnershipUi>().armed.as_ref() != Some(grant) {
        let id = format!("details-files-release-{}", grant.grant_ref.id);
        let button = components::danger_button(SharedString::from(id.clone()), "Release…")
            .debug_selector(move || id)
            .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| {
                cx.default_global::<OwnershipUi>().armed = Some(sent.clone());
                cx.notify();
            }));
        return buttons().child(button);
    }
    let files = match grant.files.as_slice() {
        [(path, _)] => path.clone(),
        files => format!("all {} files of this grant", files.len()),
    };
    let id = format!("details-files-confirm-{}", grant.grant_ref.id);
    let confirm = components::danger_button(SharedString::from(id.clone()), "Release files")
        .debug_selector(move || id)
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            cx.default_global::<OwnershipUi>().armed = None;
            send_release(s, &sent, cx);
        }));
    panel(
        format!(
            "This takes {files} away from {holder}, and other agents may claim them at once. {holder} is not stopped, and its reviews and checks may have to be redone."
        ),
        bump,
    )
    .child(
        buttons()
            .child(confirm)
            .child(cancel("details-files-cancel", cx)),
    )
}

/// Only for a lane that already holds files: those are the only record here of the lane's repo, which the host checks.
#[allow(clippy::too_many_arguments)]
pub(super) fn add_file(
    session: &DesktopSession,
    lane_id: &str,
    locks: &[&v1::FileLock],
    holder: &str,
    busy: Option<&str>,
    rejected: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<gpui::Div> {
    let repo_id = locks.first().map(|lock| lock.repo_id.clone())?;
    let one_repo = !repo_id.is_empty() && locks.iter().all(|lock| lock.repo_id == repo_id);
    if !one_repo || !session.snapshot.plan_nodes.contains_key(lane_id) {
        return None;
    }
    if busy.is_some() {
        return (busy == Some(add_file_key(lane_id).as_str())).then(|| sending(bump));
    }
    let input = text_input::input_for(
        &format!("details-files-path-{lane_id}"),
        TextInputConfig::single_line("Path in the repo; end a folder with /"),
        cx,
    );
    let lane = lane_id.to_owned();
    if cx.default_global::<OwnershipUi>().adding_to.as_deref() != Some(lane_id) {
        let id = format!("details-files-add-{lane_id}");
        let open = components::secondary_button(SharedString::from(id.clone()), "Add a file…")
            .debug_selector(move || id)
            .on_click(cx.listener(move |_, _: &ClickEvent, window, cx| {
                let ui = cx.default_global::<OwnershipUi>();
                ui.adding_to = Some(lane.clone());
                ui.input_error = None;
                input.update(cx, |input, cx| {
                    if !rejected {
                        input.clear(cx);
                    }
                    input.focus(window, cx);
                });
                cx.notify();
            }));
        return Some(buttons().child(open));
    }
    let text = format!(
        "{holder} becomes the only one allowed to change this path in {repo_id}. Its reviews and checks may have to be redone."
    );
    let input_error = cx.default_global::<OwnershipUi>().input_error;
    let field = components::input_shell().child(input.clone());
    let grant = components::primary_button("details-files-grant", "Grant")
        .debug_selector(|| "details-files-grant".to_owned())
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
            let path = input.read(cx).text().trim().to_owned();
            if path.is_empty() {
                cx.default_global::<OwnershipUi>().input_error = Some("Type a path to grant.");
                cx.notify();
                return;
            }
            let ui = cx.default_global::<OwnershipUi>();
            ui.adding_to = None;
            ui.input_error = None;
            send_grant(s, &lane, &repo_id, path, cx);
        }));
    Some(
        panel(text, bump)
            .child(field)
            .children(
                input_error.map(|msg| {
                    components::text(theme::size::CHROME_SMALL + bump, theme::DANGER, msg)
                }),
            )
            .child(
                buttons()
                    .child(grant)
                    .child(cancel("details-files-add-cancel", cx)),
            ),
    )
}

fn lane_meta(session: &DesktopSession, lane_id: &str) -> Option<v1::CommandMeta> {
    let scope = session.store.scope();
    Some(v1::CommandMeta {
        target: Some(v1::Target {
            environment_id: scope.environment_id.clone(),
            node_id: Some(lane_id.to_owned()),
            ..Default::default()
        }),
        device_id: scope.device_id.clone(),
        ..Default::default()
    })
}

fn send_release(session: &DesktopSession, grant: &Grant, cx: &mut Context<DesktopSession>) {
    let command = Command::ReleaseFiles(v1::ReleaseFilesRequest {
        meta: lane_meta(session, &grant.lane_id),
        grant_ref: Some(grant.grant_ref.clone()),
        repo_id: grant.repo_id.clone(),
        ownership_version: grant.version,
    });
    live::act::<Ownership>(
        session,
        release_key(&grant.grant_ref.id),
        "release files",
        command,
        cx,
    );
}

fn send_grant(
    session: &mut DesktopSession,
    lane_id: &str,
    repo_id: &str,
    path: String,
    cx: &mut Context<DesktopSession>,
) {
    let Some(node) = session.snapshot.plan_nodes.get(lane_id) else {
        live::set_action_error::<Ownership>("This plan node is no longer in the plan.", cx);
        return;
    };
    let command = Command::GrantFiles(v1::GrantFilesRequest {
        meta: lane_meta(session, lane_id),
        repo_id: repo_id.to_owned(),
        ownership_version: node.ownership_version,
        paths: vec![path],
        batch_ref: None,
    });
    live::act::<Ownership>(session, add_file_key(lane_id), "grant files", command, cx);
}
