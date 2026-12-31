//! Designs attached to a message: the host reads them, and the card fetches a source only on request.

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{ClientError, v1};
use akort_gpui::session::{AgentTarget, DesktopSession};
use akort_gpui::views::agent_chat::design_card::{
    AkDesignCardStatus, CardText, MAX_AKDESIGN_ATTACHMENT_BYTES, attachment_design_source,
    cached_card_status, cached_card_text, source_card_cache_key,
};
use akort_gpui::views::design_inspector::akdesign::AkDesignSource;
use akort_gpui::views::design_inspector::{DesignInspectorUiState, attachment_design_kind};
use gpui::{Entity, TestAppContext, VisualTestContext};

use super::harness::{AttachmentHost, PNG_4X3, boot, click, draw, drive_card, passed, sha};

const ITEM: &str = "item-1";

fn target(session: &Entity<DesktopSession>, cx: &TestAppContext) -> AgentTarget {
    AgentTarget {
        mission_id: session.read_with(cx, |s, _| s.active_mission_id.clone()),
        agent_id: "agent-upload".to_owned(),
        thread_id: "thread-upload".to_owned(),
    }
}

fn attached(id: &str, name: &str, media_type: &str) -> v1::Attachment {
    v1::Attachment {
        id: id.to_owned(),
        name: name.to_owned(),
        media_type: media_type.to_owned(),
        byte_size: 16,
        sha256: sha('c'),
        artifact: Some(v1::Ref {
            kind: "artifact".to_owned(),
            id: id.to_owned(),
            revision: 1,
            environment_id: ENV_LOCAL.to_owned(),
        }),
        ..Default::default()
    }
}

fn message(target: &AgentTarget, attachments: Vec<v1::Attachment>) -> v1::TranscriptItem {
    v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            id: ITEM.to_owned(),
            ..Default::default()
        }),
        thread_id: target.thread_id.clone(),
        attachments,
        ..Default::default()
    }
}

fn source_of(item: &v1::TranscriptItem, attachment: &v1::Attachment) -> AkDesignSource {
    let kind = attachment_design_kind(attachment).expect("a design");
    attachment_design_source(item, attachment, kind).expect("a whole attachment")
}

fn drive_text(rt: &tokio::runtime::Runtime, cx: &mut VisualTestContext, key: &str) -> CardText {
    for _ in 0..500 {
        rt.block_on(async { tokio::task::yield_now().await });
        cx.run_until_parked();
        match cx.read(|app| cached_card_text(key, app)) {
            None | Some(CardText::Loading { .. }) => {}
            Some(text) => {
                draw(cx);
                return text;
            }
        }
    }
    panic!("the source under {key} did not load");
}

#[gpui::test]
fn every_kind_is_drawn_through_its_message(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    let target = target(&session, cx);
    let attachments = vec![
        attached("a0", "Hero.FIG", "application/octet-stream"),
        attached("a1", "home.akd", "application/octet-stream"),
        attached("a2", "", "TEXT/X-AKDESIGN; charset=utf-8"),
    ];
    let item = message(&target, attachments.clone());
    for title in ["Hero", "Home", "Card"] {
        intercept.push_preview(passed(title));
        intercept.push_png(PNG_4X3);
    }
    let (_, vcx) = cx.add_window_view(|_, _| AttachmentHost {
        session: session.clone(),
        target: target.clone(),
        item: item.clone(),
        item_key: "tr".to_owned(),
    });
    draw(vcx);
    for open in [
        "akd-open-att-tr-a0",
        "akd-open-att-tr-a1",
        "akd-open-att-tr-a2",
    ] {
        assert!(vcx.debug_bounds(open).is_some(), "{open} is there at once");
    }

    for attachment in &attachments {
        let source = source_of(&item, attachment);
        let key = session.read_with(vcx, |s, _| source_card_cache_key(s, Some(&target), &source));
        drive_card(&rt, vcx, &key);
        let status = vcx.read(|app| cached_card_status(&key, app));
        assert!(
            matches!(
                status,
                Some(AkDesignCardStatus::Ready { image: Some(_), .. })
            ),
            "{status:?}"
        );
    }
    draw(vcx);

    let asked: Vec<_> = attachments
        .iter()
        .map(|attachment| {
            let source = v1::DesignAttachmentSource {
                item_id: ITEM.to_owned(),
                artifact_id: attachment.id.clone(),
                sha256: sha('c'),
            };
            Some(v1::render_design_preview_request::Source::Attachment(
                source,
            ))
        })
        .collect();
    {
        let requests = intercept.state.preview_reqs.lock();
        let sources: Vec<_> = requests.iter().map(|req| req.source.clone()).collect();
        assert_eq!(sources, asked);
        for request in requests.iter() {
            let mission_id = request.target.as_ref().and_then(|t| t.mission_id.as_ref());
            assert_eq!(mission_id, Some(&target.mission_id));
        }
        let fetched = intercept.state.artifact_reqs.lock();
        assert!(fetched.iter().all(|fetch| fetch.artifact_id == "png-1"));
    }
    for pill in [
        "akd-pill-att-tr-a0-.fig",
        "akd-pill-att-tr-a1-.akd",
        "akd-pill-att-tr-a2-.akdesign",
    ] {
        assert!(vcx.debug_bounds(pill).is_some(), "{pill}");
    }
    assert!(vcx.debug_bounds("akd-toggle-att-tr-a0").is_none());
    assert!(vcx.debug_bounds("akd-toggle-att-tr-a1").is_some());
    assert!(vcx.debug_bounds("akd-toggle-att-tr-a2").is_some());
    store.close();
}

#[gpui::test]
fn the_source_loads_when_it_is_asked_for_and_can_be_tried_again(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    let target = target(&session, cx);
    let attachment = attached("a1", "home.akd", "application/octet-stream");
    let item = message(&target, vec![attachment.clone()]);
    let source = source_of(&item, &attachment);
    let key = session.read_with(cx, |s, _| source_card_cache_key(s, Some(&target), &source));
    intercept.push_preview(passed("Home"));
    intercept.push_png(PNG_4X3);
    let (_, vcx) = cx.add_window_view(|_, _| AttachmentHost {
        session: session.clone(),
        target: target.clone(),
        item,
        item_key: "tr".to_owned(),
    });
    draw(vcx);
    drive_card(&rt, vcx, &key);
    draw(vcx);
    assert_eq!(vcx.read(|app| cached_card_text(&key, app)), None);

    intercept.push_artifact_bytes(&[0xff, 0xfe, 0x00, 0x80]);
    click(vcx, "akd-toggle-att-tr-a1");
    let failed = drive_text(&rt, vcx, &key);
    assert_eq!(failed, CardText::Failed("This file is not text".to_owned()));
    assert!(vcx.debug_bounds("akd-reason-att-tr-a1").is_some());

    let text = "artboard \"Home\" 400x300 {}";
    intercept.push_artifact_bytes(text.as_bytes());
    click(vcx, "akd-retry-att-tr-a1");
    assert_eq!(drive_text(&rt, vcx, &key), CardText::Ready(text.into()));
    assert!(vcx.debug_bounds("akd-reason-att-tr-a1").is_none());

    click(vcx, "akd-toggle-att-tr-a1");
    click(vcx, "akd-toggle-att-tr-a1");
    let fetched: Vec<_> = {
        let requests = intercept.state.artifact_reqs.lock();
        let ids = requests.iter().map(|fetch| fetch.artifact_id.clone());
        ids.collect()
    };
    assert_eq!(fetched, ["png-1", "a1", "a1"], "a loaded source is kept");
    assert_eq!(intercept.state.preview_reqs.lock().len(), 1);

    intercept.push_preview(v1::RenderDesignPreviewResponse {
        unavailable_reason: "stub".to_owned(),
        ..Default::default()
    });
    click(vcx, "akd-open-att-tr-a1");
    let opened = vcx.read(|app| {
        let ui = app.try_global::<DesignInspectorUiState>();
        ui.and_then(|ui| ui.akdesign_source().cloned())
    });
    assert_eq!(opened, Some(source));
    store.close();
}

#[gpui::test]
fn a_broken_attachment_says_so_and_asks_the_host_nothing(cx: &mut TestAppContext) {
    let (_rt, session, store, intercept) = boot(cx);
    let target = target(&session, cx);
    let whole = |id: &str| attached(id, "home.akd", "application/octet-stream");
    let attachments = vec![
        v1::Attachment {
            artifact: None,
            ..whole("b0")
        },
        v1::Attachment {
            sha256: "not-a-sha".to_owned(),
            ..whole("b1")
        },
        v1::Attachment {
            byte_size: MAX_AKDESIGN_ATTACHMENT_BYTES as u64 + 1,
            ..whole("b2")
        },
    ];
    let item = message(&target, attachments);
    let (_, vcx) = cx.add_window_view(|_, _| AttachmentHost {
        session: session.clone(),
        target: target.clone(),
        item,
        item_key: "tr".to_owned(),
    });
    draw(vcx);
    for status in [
        "akd-status-att-tr-b0-Failed",
        "akd-status-att-tr-b1-Failed",
        "akd-status-att-tr-b2-Failed",
    ] {
        assert!(vcx.debug_bounds(status).is_some(), "{status}");
    }
    assert!(vcx.debug_bounds("akd-open-att-tr-b0").is_none());
    assert!(intercept.state.call_log.lock().is_empty());
    store.close();
}

#[gpui::test]
fn a_design_that_the_host_refuses_can_be_tried_again(cx: &mut TestAppContext) {
    let (rt, session, store, intercept) = boot(cx);
    let target = target(&session, cx);
    let attachment = attached("a0", "Hero.FIG", "application/octet-stream");
    let item = message(&target, vec![attachment.clone()]);
    let source = source_of(&item, &attachment);
    let key = session.read_with(cx, |s, _| source_card_cache_key(s, Some(&target), &source));
    let refusal = ClientError::InvalidArgument("not a design".to_owned());
    intercept.push_preview_err(refusal);
    let (_, vcx) = cx.add_window_view(|_, _| AttachmentHost {
        session: session.clone(),
        target: target.clone(),
        item,
        item_key: "tr".to_owned(),
    });
    draw(vcx);
    drive_card(&rt, vcx, &key);
    draw(vcx);
    assert!(vcx.debug_bounds("akd-status-att-tr-a0-Failed").is_some());

    intercept.push_preview(passed("Hero"));
    intercept.push_png(PNG_4X3);
    click(vcx, "akd-retry-att-tr-a0");
    drive_card(&rt, vcx, &key);
    draw(vcx);
    assert!(vcx.debug_bounds("akd-status-att-tr-a0-0 errors").is_some());
    store.close();
}
