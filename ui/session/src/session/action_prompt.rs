//! Action prompts: where their buttons lead, and which one shows as a banner or a modal.

use gpui::Context;

use super::{DesktopSession, PanelTab, SettingsAnchor, SettingsPage};
use crate::v1;
use crate::v1::owner_request::Body;
use crate::v1::prompt_action::Behavior;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActionPromptRouteTarget {
    NeedsYou,
    Settings(SettingsPage, Option<SettingsAnchor>),
}

/// `None` for anything outside `akort_proto::ALLOWED_ACTION_PROMPT_ROUTES`.
pub fn parse_action_prompt_route(route: &str) -> Option<ActionPromptRouteTarget> {
    let (page, section) = match route {
        "needs_you" => return Some(ActionPromptRouteTarget::NeedsYou),
        "settings:accounts" => (SettingsPage::Accounts, None),
        "settings:models" => (SettingsPage::Models, None),
        "settings:app" => (SettingsPage::App, None),
        "settings:keyboard" => (SettingsPage::Keyboard, None),
        "settings:tools" => (SettingsPage::Tools, None),
        "settings:tools#browser" => (SettingsPage::Tools, Some("browser")),
        "settings:tools#mcp" => (SettingsPage::Tools, Some("mcp")),
        "settings:tools#github" => (SettingsPage::Tools, Some("github")),
        "settings:machines" => (SettingsPage::Machines, None),
        _ => return None,
    };
    Some(ActionPromptRouteTarget::Settings(
        page,
        section.map(SettingsAnchor::Section),
    ))
}

pub(super) fn request_id(request: &v1::OwnerRequest) -> &str {
    request.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

impl DesktopSession {
    /// Returns whether the route was opened; a refused one is logged and shown as an error toast.
    pub fn navigate_action_prompt_route(&mut self, route: &str, cx: &mut Context<Self>) -> bool {
        match parse_action_prompt_route(route) {
            Some(ActionPromptRouteTarget::NeedsYou) => self.set_tab(PanelTab::NeedsYou, cx),
            Some(ActionPromptRouteTarget::Settings(page, Some(anchor))) => {
                self.open_settings_at(page, anchor, cx);
            }
            Some(ActionPromptRouteTarget::Settings(page, None)) => self.open_settings(page, cx),
            None => {
                tracing::warn!(route, "rejected unknown action prompt route");
                self.push_error_toast(
                    "Could not open this page",
                    Some("The prompt points to a page Akort does not know.".into()),
                    cx,
                );
                return false;
            }
        }
        true
    }

    /// Returns whether the URL was opened; a refused one is logged and shown as an error toast.
    pub fn open_action_prompt_doc_url(&mut self, url: &str, cx: &mut Context<Self>) -> bool {
        match akort_proto::validate_action_prompt_doc_url("action.open_doc_url", url) {
            Ok(()) => {
                cx.open_url(url);
                true
            }
            Err(err) => {
                tracing::warn!(url, error = %err, "rejected disallowed action prompt doc url");
                self.push_error_toast(
                    "Could not open this link",
                    Some("The prompt links to a site Akort does not allow.".into()),
                    cx,
                );
                false
            }
        }
    }

    /// Only a resolve action answers the request; the others leave it open.
    pub fn execute_action_prompt_action(
        &mut self,
        request_id: &str,
        action: &v1::PromptAction,
        cx: &mut Context<Self>,
    ) {
        let opened = match action.behavior.as_ref() {
            Some(Behavior::Resolve(true)) => {
                let key = action.action_id.clone();
                let answer = v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::OptionKey(key)),
                };
                self.answer_request(request_id, answer, cx);
                return;
            }
            Some(Behavior::NavigateRoute(route)) => {
                if parse_action_prompt_route(route) == Some(ActionPromptRouteTarget::NeedsYou) {
                    self.open_request(request_id, cx);
                    true
                } else {
                    self.navigate_action_prompt_route(route, cx)
                }
            }
            Some(Behavior::OpenDocUrl(url)) => self.open_action_prompt_doc_url(url, cx),
            None | Some(Behavior::Resolve(false)) => {
                tracing::warn!(
                    request_id,
                    action_id = %action.action_id,
                    "ignored invalid action prompt action behavior"
                );
                return;
            }
        };
        if opened && !action.keeps_open {
            self.dismiss_action_prompt_overlay(request_id, cx);
        }
    }

    pub fn active_action_prompt_banner(&self) -> Option<(v1::OwnerRequest, v1::ActionPromptBody)> {
        self.active_action_prompt(v1::PromptSurface::Banner)
    }

    pub fn active_action_prompt_modal(&self) -> Option<(v1::OwnerRequest, v1::ActionPromptBody)> {
        self.active_action_prompt(v1::PromptSurface::Modal)
    }

    /// The first eligible banner prompt whose row is not currently drawn in the drawer or on the page.
    pub fn shown_prompt_banner(&self) -> Option<&v1::OwnerRequest> {
        let mut cached = self.snapshot.requests.values();
        if !cached.any(|request| {
            self.prompt_shown_on(request, v1::PromptSurface::Banner)
                .is_some()
        }) {
            return None;
        }
        let listed = self.listed_requests();
        self.owner_requests().into_iter().find(|request| {
            self.prompt_shown_on(request, v1::PromptSurface::Banner)
                .is_some()
                && !listed.contains(request_id(request))
        })
    }

    /// The recovery banner to draw: an open recovery drawer's own batch, else the newest unseen batch not currently listed.
    pub fn shown_recovery_banner(&self) -> Option<akort_client::RecoveryBanner> {
        if let Some(batch) = self
            .open_recovery_drawer_id()
            .and_then(|id| self.snapshot.recovery_batches.get(id))
        {
            return Some(akort_client::RecoveryBanner {
                recovery_id: batch.recovery_id.clone(),
                unresolved_count: batch.unresolved_count,
                total_leads: batch.total_leads,
            });
        }
        if self.snapshot.recovery_batches.is_empty() {
            return None;
        }
        let mut excluded = self.listed_requests();
        excluded.extend(self.center.seen_recoveries.iter().cloned());
        self.snapshot.recovery_banner_except(&excluded)
    }

    /// Hides the banner or modal of a request on this device; the request stays open.
    pub fn dismiss_action_prompt_overlay(&mut self, request_id: &str, cx: &mut Context<Self>) {
        self.dismissed_action_prompt_overlays
            .insert(request_id.to_owned());
        cx.notify();
    }

    /// Returns whether a modal was open.
    pub fn dismiss_active_action_prompt_modal(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((request, _)) = self.active_action_prompt_modal() else {
            return false;
        };
        self.dismiss_action_prompt_overlay(request_id(&request), cx);
        true
    }

    fn active_action_prompt(
        &self,
        surface: v1::PromptSurface,
    ) -> Option<(v1::OwnerRequest, v1::ActionPromptBody)> {
        // Runs several times a render, so the requests are sorted only when one can match.
        let mut cached = self.snapshot.requests.values();
        if !cached.any(|request| self.prompt_shown_on(request, surface).is_some()) {
            return None;
        }
        self.owner_requests().into_iter().find_map(|request| {
            let prompt = self.prompt_shown_on(request, surface)?;
            Some((request.clone(), prompt.clone()))
        })
    }

    fn prompt_shown_on<'a>(
        &self,
        request: &'a v1::OwnerRequest,
        surface: v1::PromptSurface,
    ) -> Option<&'a v1::ActionPromptBody> {
        let Some(Body::ActionPrompt(prompt)) = request.body.as_ref() else {
            return None;
        };
        let mission = self.snapshot.needs_you_source(request).mission_id;
        let shown = request.resolution.is_none()
            && prompt.surface == Some(surface as i32)
            && mission.is_none_or(|id| id == self.active_mission_id)
            && !self
                .dismissed_action_prompt_overlays
                .contains(request_id(request));
        shown.then_some(prompt)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use akort_ui_kit::shortcuts::DismissTarget;
    use gpui::{Entity, TestAppContext};

    use super::*;
    use crate::request_text::{outcome_label, request_question};
    use crate::test_support::test_session;
    use crate::v1::request_answer::Answer;

    const DOC_URL: &str = "https://akort.dev/docs/browser";

    fn action(id: &str, behavior: Option<Behavior>, keeps_open: bool) -> v1::PromptAction {
        v1::PromptAction {
            action_id: id.to_owned(),
            label: format!("Label {id}"),
            behavior,
            keeps_open,
            ..Default::default()
        }
    }

    fn prompt(id: &str, surface: v1::PromptSurface, mission: Option<&str>) -> v1::OwnerRequest {
        v1::OwnerRequest {
            r#ref: Some(v1::Ref {
                id: id.to_owned(),
                ..Default::default()
            }),
            source_mission_id: mission.map(str::to_owned),
            body: Some(Body::ActionPrompt(v1::ActionPromptBody {
                title: "Connect the browser".to_owned(),
                surface: Some(surface as i32),
                actions: vec![action("retry", Some(Behavior::Resolve(true)), false)],
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    fn session_with(
        cx: &mut TestAppContext,
        requests: Vec<v1::OwnerRequest>,
    ) -> Entity<DesktopSession> {
        let session = test_session(cx, false);
        session.update(cx, |s, cx| {
            s.detach_store_feed();
            s.publish_edit_for_test(
                |next| {
                    let rows = requests.into_iter();
                    let rows = rows.map(|request| (request_id(&request).to_owned(), request));
                    next.requests = Arc::new(rows.collect());
                },
                cx,
            );
        });
        session
    }

    fn shown_id(shown: Option<(v1::OwnerRequest, v1::ActionPromptBody)>) -> Option<String> {
        shown.map(|(request, _)| request_id(&request).to_owned())
    }

    #[test]
    fn every_allowed_route_has_its_own_target() {
        let mut targets = Vec::new();
        for route in akort_proto::ALLOWED_ACTION_PROMPT_ROUTES {
            let target = parse_action_prompt_route(route);
            let target = target.unwrap_or_else(|| panic!("{route} has no target"));
            assert!(!targets.contains(&target), "{route} repeats a target");
            targets.push(target);
        }
        assert_eq!(
            parse_action_prompt_route("settings:tools#browser"),
            Some(ActionPromptRouteTarget::Settings(
                SettingsPage::Tools,
                Some(SettingsAnchor::Section("browser")),
            ))
        );
    }

    #[test]
    fn unknown_routes_are_rejected() {
        for route in [
            "",
            "home",
            "Needs_You",
            " needs_you",
            "settings:",
            "settings:unknown",
            "settings:tools#",
            "settings:tools#unknown",
            "settings:app#browser",
            "https://akort.dev",
        ] {
            assert_eq!(parse_action_prompt_route(route), None, "{route:?}");
        }
    }

    #[test]
    fn a_prompt_is_asked_by_its_title_and_answered_by_its_action_label() {
        let request = prompt("p", v1::PromptSurface::NeedsYou, None);
        assert_eq!(
            request_question(&request).as_deref(),
            Some("Connect the browser")
        );
        let known = Answer::OptionKey("retry".to_owned());
        assert_eq!(outcome_label(&request, Some(&known)), "Label retry");
        let unknown = Answer::OptionKey("gone".to_owned());
        assert_eq!(outcome_label(&request, Some(&unknown)), "Answered: gone");
    }

    #[gpui::test]
    fn overlays_follow_surface_mission_and_dismissal(cx: &mut TestAppContext) {
        let session = session_with(
            cx,
            vec![
                prompt("inbox", v1::PromptSurface::NeedsYou, None),
                prompt("banner", v1::PromptSurface::Banner, Some("")),
                prompt("modal", v1::PromptSurface::Modal, Some("elsewhere")),
            ],
        );
        session.update(cx, |s, cx| {
            let banner = shown_id(s.active_action_prompt_banner());
            assert_eq!(banner.as_deref(), Some("banner"));
            assert_eq!(shown_id(s.active_action_prompt_modal()), None);
            assert!(!s.dismiss_active_action_prompt_modal(cx));

            s.active_mission_id = "elsewhere".to_owned();
            assert_eq!(s.top_overlay(), Some(DismissTarget::ActionPromptModal));
            s.dismiss_layer(DismissTarget::ActionPromptModal, cx);
            assert_eq!(s.top_overlay(), None);

            s.dismiss_action_prompt_overlay("banner", cx);
            assert_eq!(shown_id(s.active_action_prompt_banner()), None);
            assert_eq!(s.owner_requests().len(), 3, "dismissing answers nothing");
        });
    }

    #[gpui::test]
    fn a_prompt_without_a_mission_follows_its_source_agent(cx: &mut TestAppContext) {
        let session = session_with(
            cx,
            [None, Some("")]
                .into_iter()
                .zip([v1::PromptSurface::Banner, v1::PromptSurface::Modal])
                .map(|(mission, surface)| v1::OwnerRequest {
                    source_id: "agent-child".to_owned(),
                    ..prompt(surface.as_str_name(), surface, mission)
                })
                .collect(),
        );
        session.update(cx, |s, cx| {
            s.publish_edit_for_test(
                |next| {
                    let agent = |parent: Option<&str>| v1::Agent {
                        parent_id: parent.map(str::to_owned),
                        ..Default::default()
                    };
                    let agents = [
                        ("agent-root".to_owned(), agent(None)),
                        ("agent-child".to_owned(), agent(Some("agent-root"))),
                    ];
                    next.agents = Arc::new(agents.into_iter().collect());
                    let mission = v1::Mission {
                        root_id: "agent-root".to_owned(),
                        ..Default::default()
                    };
                    let missions = [("mission-source".to_owned(), mission)];
                    next.missions = Arc::new(missions.into_iter().collect());
                },
                cx,
            );
            for (active, shown) in [("elsewhere", false), ("mission-source", true)] {
                s.active_mission_id = active.to_owned();
                assert_eq!(s.active_action_prompt_banner().is_some(), shown, "{active}");
                assert_eq!(s.active_action_prompt_modal().is_some(), shown, "{active}");
            }
        });
    }

    #[gpui::test]
    fn links_close_the_overlay_only_when_they_open_and_do_not_keep_it(cx: &mut TestAppContext) {
        let session = session_with(cx, vec![prompt("modal", v1::PromptSurface::Modal, None)]);
        let run = |cx: &mut TestAppContext, behavior: Option<Behavior>, keeps_open: bool| {
            session.update(cx, |s, cx| {
                let action = action("go", behavior, keeps_open);
                s.execute_action_prompt_action("modal", &action, cx);
                (s.active_action_prompt_modal().is_some(), s.toasts.len())
            })
        };
        let doc = |url: &str| Some(Behavior::OpenDocUrl(url.to_owned()));
        let route = |route: &str| Some(Behavior::NavigateRoute(route.to_owned()));

        assert_eq!(run(cx, None, false), (true, 0));
        assert_eq!(run(cx, Some(Behavior::Resolve(false)), false), (true, 0));
        assert_eq!(run(cx, route("settings:nowhere"), false), (true, 1));
        assert_eq!(run(cx, doc("https://example.com/"), false), (true, 2));
        assert_eq!(cx.opened_url(), None);
        assert_eq!(run(cx, doc(DOC_URL), true), (true, 2));
        assert_eq!(cx.opened_url().as_deref(), Some(DOC_URL));
        assert_eq!(run(cx, route("settings:tools#mcp"), false), (false, 2));
        session.read_with(cx, |s, _| {
            assert!(s.settings_open);
            assert_eq!(s.settings_page, SettingsPage::Tools);
            assert_eq!(s.settings_anchor, Some(SettingsAnchor::Section("mcp")));
            assert_eq!(s.owner_requests().len(), 1, "a link answers nothing");
        });
    }

    fn banner_at(id: &str, mission: Option<&str>, created_at_secs: i64) -> v1::OwnerRequest {
        v1::OwnerRequest {
            created_at: Some(akort_proto::utc_to_timestamp(
                chrono::DateTime::from_timestamp(created_at_secs, 0).unwrap(),
            )),
            ..prompt(id, v1::PromptSurface::Banner, mission)
        }
    }

    fn recovery_batch(id: &str, unresolved: u64, created_at_secs: i64) -> v1::RecoveryBatch {
        v1::RecoveryBatch {
            recovery_id: id.to_owned(),
            unresolved_count: unresolved,
            total_leads: unresolved,
            created_at: Some(akort_proto::utc_to_timestamp(
                chrono::DateTime::from_timestamp(created_at_secs, 0).unwrap(),
            )),
            ..Default::default()
        }
    }

    #[gpui::test]
    fn shown_prompt_banner_returns_fourth_prompt_when_drawer_lists_first_three(
        cx: &mut TestAppContext,
    ) {
        let session = session_with(
            cx,
            vec![
                banner_at("p1", Some("m1"), 1),
                banner_at("p2", Some("m1"), 2),
                banner_at("p3", Some("m1"), 3),
                banner_at("p4", Some("m1"), 4),
            ],
        );
        session.update(cx, |s, cx| {
            s.publish_edit_for_test(
                |next| {
                    let mission = v1::Mission {
                        r#ref: Some(v1::Ref {
                            id: "m1".to_owned(),
                            ..Default::default()
                        }),
                        project_id: "proj-a".to_owned(),
                        ..Default::default()
                    };
                    next.missions = Arc::new([("m1".to_owned(), mission)].into_iter().collect());
                },
                cx,
            );
            s.active_mission_id = "m1".to_owned();
            s.center.drawer_open = true;

            assert_eq!(s.shown_prompt_banner().map(request_id), Some("p4"));

            s.dismiss_action_prompt_overlay("p4", cx);
            assert_eq!(s.shown_prompt_banner().map(request_id), None);
        });
    }

    #[gpui::test]
    fn shown_prompt_banner_is_none_when_all_prompts_are_listed(cx: &mut TestAppContext) {
        let session = session_with(
            cx,
            vec![
                banner_at("p1", Some("m1"), 1),
                banner_at("p2", Some("m1"), 2),
                banner_at("p3", Some("m1"), 3),
            ],
        );
        session.update(cx, |s, cx| {
            s.publish_edit_for_test(
                |next| {
                    let mission = v1::Mission {
                        r#ref: Some(v1::Ref {
                            id: "m1".to_owned(),
                            ..Default::default()
                        }),
                        project_id: "proj-a".to_owned(),
                        ..Default::default()
                    };
                    next.missions = Arc::new([("m1".to_owned(), mission)].into_iter().collect());
                },
                cx,
            );
            s.active_mission_id = "m1".to_owned();
            s.center.drawer_open = true;

            assert_eq!(s.shown_prompt_banner().map(request_id), None);
        });
    }

    #[gpui::test]
    fn shown_prompt_banner_shows_prompt_outside_page_project_filter(cx: &mut TestAppContext) {
        let session = session_with(
            cx,
            vec![
                banner_at("p-in", Some("m1"), 1),
                banner_at("p-out", None, 2),
            ],
        );
        session.update(cx, |s, cx| {
            s.publish_edit_for_test(
                |next| {
                    let mission = v1::Mission {
                        r#ref: Some(v1::Ref {
                            id: "m1".to_owned(),
                            ..Default::default()
                        }),
                        project_id: "proj-a".to_owned(),
                        ..Default::default()
                    };
                    next.missions = Arc::new([("m1".to_owned(), mission)].into_iter().collect());
                },
                cx,
            );
            s.active_mission_id = "m1".to_owned();
            s.center.project = Some("proj-a".to_owned());
            s.open_command_center(crate::session::CommandCenterView::Overview, cx);

            assert!(s.request_is_listed("p-in"));
            assert!(!s.request_is_listed("p-out"));
            assert_eq!(s.shown_prompt_banner().map(request_id), Some("p-out"));
        });
    }

    #[gpui::test]
    fn shown_recovery_banner_surfaces_older_batch_when_newer_is_listed(cx: &mut TestAppContext) {
        let session = session_with(cx, Vec::new());
        session.update(cx, |s, cx| {
            s.publish_edit_for_test(
                |next| {
                    let mission = v1::Mission {
                        r#ref: Some(v1::Ref {
                            id: "m1".to_owned(),
                            ..Default::default()
                        }),
                        project_id: "proj-a".to_owned(),
                        ..Default::default()
                    };
                    next.missions = Arc::new([("m1".to_owned(), mission)].into_iter().collect());
                    next.recovery_batches = Arc::new(
                        [
                            ("rec-old".to_owned(), recovery_batch("rec-old", 1, 10)),
                            ("rec-new".to_owned(), recovery_batch("rec-new", 2, 20)),
                        ]
                        .into_iter()
                        .collect(),
                    );
                },
                cx,
            );
            s.active_mission_id = "m1".to_owned();
            s.center.drawer_open = true;

            assert!(s.request_is_listed("rec-new"));
            assert!(!s.request_is_listed("rec-old"));
            assert_eq!(
                s.shown_recovery_banner().map(|b| b.recovery_id),
                Some("rec-old".to_owned())
            );

            s.center.seen_recoveries.insert("rec-old".to_owned());
            assert_eq!(s.shown_recovery_banner(), None);

            s.open_recovery_drawer("rec-new".to_owned(), cx);
            assert_eq!(
                s.shown_recovery_banner().map(|b| b.recovery_id),
                Some("rec-new".to_owned())
            );
        });
    }
}
