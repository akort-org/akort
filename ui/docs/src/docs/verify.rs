//! "Mark as checked": one step when the commit is proven, otherwise a form that asks for it.

use std::collections::{HashMap, HashSet};

use gpui::{Entity, EntityId, Global};

use super::*;
use akort_ui_kit::text_input::{TextInput, TextInputConfig, TextInputEvent, input_for};
use akort_ui_session::session::Failure;

const LABEL: &str = "Mark as checked";
const HELP: &str = "Paste the commit you checked this doc against";
const INVALID: &str = "A commit is 4 to 64 characters, using only 0-9 and a-f";

/// Environment, project and doc.
type DocKey = (String, String, String);

struct CheckForm {
    doc: DocKey,
    submitting: bool,
    error: Option<String>,
}

#[derive(Default)]
struct CheckForms {
    open: HashMap<EntityId, CheckForm>,
    subscribed: HashSet<EntityId>,
}
impl Global for CheckForms {}

fn doc_key(session: &DesktopSession, project_id: &str, doc_id: &str) -> DocKey {
    let (env, project) = cache_key(session, project_id);
    (env, project, doc_id.to_owned())
}

fn open_form<'a>(cx: &'a mut Cx<'_>) -> Option<&'a mut CheckForm> {
    let session_id = cx.entity_id();
    cx.default_global::<CheckForms>().open.get_mut(&session_id)
}

pub(super) fn commit_input(cx: &mut Cx) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("For example 4f2a91c");
    cfg.monospace = true;
    cfg.font_size = size::MONO_LOG;
    cfg.line_height = size::MONO_LOG_LINE;
    let key = format!("docs-check-commit:{}", cx.entity_id().as_u64());
    let input = input_for(&key, cfg, cx);
    let forms = cx.default_global::<CheckForms>();
    if forms.subscribed.insert(input.entity_id()) {
        cx.subscribe(&input, |session, _, event, cx| match event {
            TextInputEvent::Change(_) => {
                if let Some(form) = open_form(cx) {
                    form.error = None;
                }
                cx.notify();
            }
            TextInputEvent::Submit => submit(session, cx),
            _ => {}
        })
        .detach();
    }
    input
}

/// The typed commit, when the client command that carries it would accept it.
fn typed_commit(doc_id: &str, cx: &mut Cx) -> Option<String> {
    let commit = commit_input(cx).read(cx).text().trim().to_owned();
    akort_client::Command::docs_mark_verified(None, doc_id, commit.as_str())
        .is_ok()
        .then_some(commit)
}

fn open(doc: DocKey, cx: &mut Cx) {
    if open_form(cx).is_some_and(|form| form.submitting) {
        return;
    }
    commit_input(cx).update(cx, |input, cx| input.sync_external("", cx));
    let session_id = cx.entity_id();
    let form = CheckForm {
        doc,
        submitting: false,
        error: None,
    };
    cx.default_global::<CheckForms>()
        .open
        .insert(session_id, form);
    cx.notify();
}

fn close(cx: &mut Cx) {
    let session_id = cx.entity_id();
    cx.default_global::<CheckForms>().open.remove(&session_id);
    cx.notify();
}

fn reload(session: &DesktopSession, project_id: &str, cx: &mut Cx) {
    bump_project_refresh_epoch(session, project_id);
    fetch_docs_index(session, project_id, true, cx);
}

pub(super) fn submit(session: &mut DesktopSession, cx: &mut Cx) {
    let Some(doc) = open_form(cx)
        .filter(|f| !f.submitting)
        .map(|f| f.doc.clone())
    else {
        return;
    };
    let (env, project_id, doc_id) = doc;
    if env != session.snapshot.environment_id {
        return close(cx);
    }
    let Some(commit) = typed_commit(&doc_id, cx) else {
        return;
    };
    if let Some(form) = open_form(cx) {
        (form.submitting, form.error) = (true, None);
    }
    cx.notify();
    let pid = project_id.clone();
    session.docs_mark_verified_then(
        &project_id,
        &doc_id,
        &commit,
        Failure::shown,
        cx,
        move |s, result, cx| match result {
            Ok(()) => {
                close(cx);
                reload(s, &pid, cx);
            }
            Err(reason) => {
                if let Some(form) = open_form(cx) {
                    (form.submitting, form.error) = (false, Some(reason));
                }
            }
        },
    );
}

/// The button, or nothing while this doc's form is open.
pub(super) fn render_action(
    session: &DesktopSession,
    entry: &DocSubsystemEntry,
    project_id: &str,
    bump: f32,
    cx: &mut Cx,
) -> Div {
    let holder = col(4.0).flex_none();
    let doc = doc_key(session, project_id, &entry.id);
    let (is_open, submitting) =
        open_form(cx).map_or((false, false), |form| (form.doc == doc, form.submitting));
    if is_open {
        return holder;
    }
    let id = SharedString::from(format!("docs-verify-{}", entry.id));
    if submitting {
        let reason = "Finishing the check of another doc";
        return holder.child(components::disabled_cta(id, LABEL, reason).flex_none());
    }
    let button = components::secondary_button(id, LABEL)
        .debug_selector(|| "docs-verify".to_owned())
        .flex_none();
    let projects = session.all_projects();
    let project = projects
        .iter()
        .find(|p| p.r#ref.as_ref().is_some_and(|r| r.id == project_id));
    let commit = match verification_commit(&session.snapshot, project, &session.selected_pr_id) {
        Ok(commit) => commit,
        Err(reason) => {
            return holder.child(
                button
                    .tooltip(components::text_tooltip(format!(
                        "{reason}. Enter it yourself"
                    )))
                    .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| open(doc.clone(), cx))),
            );
        }
    };
    let caption = row(4.0)
        .child(components::mono(
            size::MONO_COUNTER + bump,
            theme::BODY,
            commit.sha.chars().take(10).collect::<String>(),
        ))
        .child(
            components::text(
                size::CHROME_SMALL + bump,
                theme::MUTED,
                format!("from {}", commit.source),
            )
            .max_w(px(180.0))
            .truncate(),
        );
    let (pid, doc_id) = (project_id.to_owned(), entry.id.clone());
    let button = button.on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
        let pid = pid.clone();
        session.docs_mark_verified_then(
            &pid.clone(),
            &doc_id,
            &commit.sha,
            |message| Failure::action(message, None),
            cx,
            move |s, result, cx| {
                if result.is_ok() {
                    reload(s, &pid, cx);
                }
            },
        );
    }));
    holder.child(button).child(caption)
}

/// The commit form, while it is open for this doc.
pub(super) fn render_form(
    session: &DesktopSession,
    entry: &DocSubsystemEntry,
    project_id: &str,
    bump: f32,
    cx: &mut Cx,
) -> Option<Div> {
    let doc = doc_key(session, project_id, &entry.id);
    let form = open_form(cx).filter(|form| form.doc == doc)?;
    let (submitting, refused) = (form.submitting, form.error.clone());
    let input = commit_input(cx);
    let empty = input.read(cx).text().trim().is_empty();
    let commit = typed_commit(&entry.id, cx);
    let problem = refused.or_else(|| (!empty && commit.is_none()).then(|| INVALID.to_owned()));

    let confirm = match commit {
        _ if submitting => {
            components::disabled_cta("docs-check-saving", "Saving…", "Recording the commit")
        }
        None => components::disabled_cta("docs-check-blocked", LABEL, INVALID)
            .debug_selector(|| "docs-check-blocked".to_owned()),
        Some(commit) => components::secondary_button(
            "docs-check-confirm",
            format!(
                "Mark as checked at {}",
                commit.chars().take(10).collect::<String>()
            ),
        )
        .debug_selector(|| "docs-check-confirm".to_owned())
        .on_click(cx.listener(|session, _: &ClickEvent, _, cx| submit(session, cx))),
    };
    let cancel = if submitting {
        components::disabled_cta("docs-check-cancel", "Cancel", "Recording the commit")
    } else {
        components::ghost_button("docs-check-cancel", "Cancel")
            .debug_selector(|| "docs-check-cancel".to_owned())
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| close(cx)))
    };
    let small = size::CHROME_SMALL + bump;
    let hint = match problem {
        Some(problem) => components::text(small, theme::DANGER, problem)
            .debug_selector(|| "docs-check-error".to_owned()),
        None => components::text(small, theme::MUTED, HELP),
    };
    Some(
        col(6.0)
            .child(components::text(small, theme::BODY, "Commit"))
            .child(components::input_shell().child(div().flex_1().min_w_0().child(input)))
            .child(hint)
            .child(
                row(8.0)
                    .justify_end()
                    .pt(px(4.0))
                    .child(cancel)
                    .child(confirm.flex_none()),
            ),
    )
}
