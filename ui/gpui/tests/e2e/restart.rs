//! What the owner had typed is there again after a quit, and after an update of the host under an open window.

use akort_client::MemoryDeviceStorage;
use akort_gpui::v1::transcript_item::Body;
use akort_gpui::v1::{MessageCitation, WorktreePolicy};
use akort_gpui::views::agent_chat::citations::{
    ComposerCitationsState, snapshot_proto_citations_for_thread,
};

use crate::host::Host;
use crate::plan::write_file;
use crate::window::{App, VERSION, stored_draft};

const REPLY: &str = "The map is ready to review";
const QUOTED: &str = "ready to review";
const DRAFT: &str = "Zoom in on this part";

fn draft(app: &App, thread: &str) -> String {
    app.read(|s| s.thread_draft(thread))
}

fn quotes(app: &mut App, thread: &str) -> Vec<MessageCitation> {
    app.vcx
        .update(|_, cx| snapshot_proto_citations_for_thread(thread, cx))
}

/// Quotes the end of the agent's reply, as a selection in the chat does.
fn quote_reply(app: &mut App, thread: &str) {
    let is_reply = |body: &Option<Body>| matches!(body, Some(Body::Text(it)) if it.text == REPLY);
    app.until("the reply", |app| {
        !app.messages(thread, |item| is_reply(&item.body)).is_empty()
    });
    let reply = app.messages(thread, |item| is_reply(&item.body)).remove(0);
    let quote = MessageCitation {
        source_item_id: reply.r#ref.expect("a ref").id,
        quoted_text: QUOTED.to_owned(),
        start_offset: (REPLY.len() - QUOTED.len()) as u32,
        end_offset: REPLY.len() as u32,
        ..Default::default()
    };
    app.vcx.update(|_, cx| {
        let state = cx.default_global::<ComposerCitationsState>();
        state.attach_citation(thread, quote).expect("a quote");
    });
}

#[test]
fn a_draft_with_a_quote_and_a_file_is_back_after_a_quit_and_can_be_sent() {
    let host = Host::new();
    let root = host.mission(WorktreePolicy::SharedCheckout, REPLY);
    let thread = root.thread.as_str();
    let device = MemoryDeviceStorage::default();
    let notes = host.repo.dir().join("downloads");
    write_file(&notes, "notes.rs", b"fn main() {}\n");

    let mut app = App::open(&host, &device, VERSION, &root);
    quote_reply(&mut app, thread);
    app.pick_file("composer-queue-attach", notes.join("notes.rs"));
    app.until_uploaded(thread);
    app.type_message(DRAFT);
    let before = quotes(&mut app, thread);
    app.quit();
    let stored = stored_draft(&device, thread).expect("quitting saves the draft");
    assert_eq!(stored.text, DRAFT);

    let mut app = App::open(&host, &device, VERSION, &root);
    assert_eq!(draft(&app, thread), DRAFT);
    let after = quotes(&mut app, thread);
    assert_eq!(after, before);
    assert_eq!(after[0].quoted_text, QUOTED);
    let files = app.files(thread);
    assert_eq!(files.len(), 1);
    assert!(files[0].name == "notes.rs" && files[0].is_uploaded());

    app.type_message("!");
    app.press_enter();
    let sent = format!("{DRAFT}!");
    app.until("the message", |app| {
        let own = app.messages(thread, |item| !item.attachments.is_empty());
        own.len() == 1 && own[0].citations.len() == 1 && own[0].attachments[0].name == "notes.rs"
    });
    let told = host.turn(&root, &sent);
    assert!(told.text.contains(QUOTED), "{}", told.text);
    app.until("an empty composer", |app| {
        draft(app, thread).is_empty() && app.files(thread).is_empty()
    });
    assert!(quotes(&mut app, thread).is_empty());
    app.quit();
}

/// The window's half of an update. That the files of the bundle are replaced is for the updater's own tests.
#[test]
fn a_window_older_than_its_host_says_so_until_the_new_app_opens_with_the_draft() {
    const OLD: &str = "0.1.0";
    const NEW: &str = "0.1.1";
    let mut host = Host::new();
    host.report_version(OLD);
    let root = host.mission(WorktreePolicy::SharedCheckout, REPLY);
    let thread = root.thread.as_str();
    let device = MemoryDeviceStorage::default();
    let host_version = |app: &App| {
        app.read(|s| {
            s.update_status()
                .map(|status| status.current_version.clone())
        })
    };

    let mut app = App::open(&host, &device, OLD, &root);
    app.until("the host's version", |app| host_version(app).is_some());
    assert_eq!(host_version(&app).as_deref(), Some(OLD));
    assert_eq!(app.read(|s| s.version_notice()), None);
    app.type_message(DRAFT);

    host.update_to(NEW);
    app.until("the notice", |app| app.has("status-version-notice"));
    let notice = app.read(|s| s.version_notice()).expect("a notice");
    assert!(notice.contains("Akort was updated to 0.1.1."), "{notice}");
    app.click("status-version-notice");
    app.until("the notice in Settings", |app| {
        app.has("settings-version-notice")
    });
    assert!(app.has("status-version-notice"), "it stays");
    app.quit();

    let mut app = App::open(&host, &device, NEW, &root);
    app.until("the new version", |app| host_version(app).is_some());
    assert_eq!(host_version(&app).as_deref(), Some(NEW));
    assert_eq!(app.read(|s| s.version_notice()), None);
    assert!(!app.has("status-version-notice"));
    assert_eq!(draft(&app, thread), DRAFT);
    app.quit();
}
