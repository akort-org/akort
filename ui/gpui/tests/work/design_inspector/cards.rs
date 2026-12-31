//! Cards in the chat follow the inspector to the newest content of a project file, and then rest.

use akort_client::shadow::atlas::PROJECT_ATLAS;
use akort_client::v1;
use akort_design_host::DesignBundle;
use akort_gpui::session::DesktopSession;
use akort_gpui::theme;
use akort_gpui::views::agent_chat::design_card::{
    AkDesignCardStatus, cached_card_status, refresh_design_card, source_card_cache_key,
};
use akort_gpui::views::agent_chat::rich_text::render_rich_message_body_for_target;
use akort_gpui::views::design_inspector::akdesign::AkDesignScopeKey;
use akort_gpui::views::design_inspector::{AkDesignSource, latest_digest, open_akdesign_source};
use gpui::{
    Context, Entity, IntoElement, ParentElement, Render, Styled, TestAppContext, Window, div,
};

use super::bench::{Bench, Surface, first_design, second_design};

/// Two messages that link the same file.
struct Chat(Entity<DesktopSession>);

impl Render for Chat {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let messages = ["one", "two"].map(|key| {
            self.0.update(cx, |s, cx| {
                let body = "See designs/map.akd";
                render_rich_message_body_for_target(s, None, key, body, theme::INK, 0.0, None, cx)
            })
        });
        div().size_full().children(messages)
    }
}

fn host_answers(bench: &Bench<'_>, design: &DesignBundle) {
    bench.client.push_preview(v1::RenderDesignPreviewResponse {
        title: "Map view".to_owned(),
        content_sha256: design.digest(),
        bundle_artifact_id: "bundle-1".to_owned(),
        png_artifact_id: "png-1".to_owned(),
        check_passed: true,
        ..Default::default()
    });
}

fn until_card_shows(bench: &mut Bench<'_>, key: &str, design: &DesignBundle) {
    bench.until("the card to show the design", |bench| {
        let status = bench.vcx.read(|app| cached_card_status(key, app));
        let Some(AkDesignCardStatus::Ready { response, .. }) = status else {
            return false;
        };
        response.content_sha256 == design.digest()
    });
}

fn previews(bench: &Bench<'_>) -> usize {
    bench.client.state.preview_requests.lock().len()
}

#[gpui::test]
fn two_cards_and_the_inspector_settle_on_the_newest_content(cx: &mut TestAppContext) {
    let (old, new) = (first_design(), second_design());
    let mut bench = Bench::start(cx, Surface::Inspector);
    bench.client.serve(&old);
    bench.client.serve(&new);
    let file = AkDesignSource::WorkspaceFile {
        project_id: PROJECT_ATLAS.to_owned(),
        rel_path: "designs/map.akd".to_owned(),
    };
    let key = bench.on_session(|s, _| source_card_cache_key(s, None, &file));

    host_answers(&bench, &old);
    let session = bench.session.clone();
    bench.vcx.add_window(|_, _| Chat(session));
    until_card_shows(&mut bench, &key, &old);
    bench.settle();
    assert_eq!(previews(&bench), 1, "both cards share one preview");

    // The file changed, and the inspector is the first to see it.
    host_answers(&bench, &new);
    host_answers(&bench, &new);
    let opened = file.clone();
    bench.on_session(|s, cx| open_akdesign_source(s, opened, cx));
    bench.until_previewed();
    until_card_shows(&mut bench, &key, &new);
    bench.settle();
    assert_eq!(
        previews(&bench),
        3,
        "one for the inspector, one for the cards"
    );

    // It changed again, and the cards are the first to see it.
    host_answers(&bench, &old);
    bench.on_session(|s, cx| {
        let (target, project_id) = s.build_preview_target_for_agent(None);
        let scope = AkDesignScopeKey::from_target(&target, &project_id);
        refresh_design_card(s, file, &scope, target, cx);
    });
    until_card_shows(&mut bench, &key, &old);
    bench.settle();
    assert_eq!(previews(&bench), 4, "the cards publish what they load");
    let latest = bench.vcx.read(|app| latest_digest(&key, app));
    assert_eq!(latest, Some(old.digest()));
}
