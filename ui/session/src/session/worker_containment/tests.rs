use gpui::TestAppContext;

use super::*;
use crate::session::{BackgroundMode, TrayIcon};
use crate::test_support::test_session;

const MANAGED: BackgroundHost = BackgroundHost::Managed {
    tray: TrayIcon::Visible,
};

#[test]
fn only_a_managed_host_that_differs_needs_a_new_start() {
    for allow_uncontained in [false, true] {
        for applied in [None, Some(false), Some(true)] {
            let containment = WorkerContainment {
                allow_uncontained,
                applied,
            };
            let differs = applied == Some(!allow_uncontained);
            assert_eq!(containment.needs_new_host(MANAGED), differs);
            for host in [BackgroundHost::Unknown, BackgroundHost::External] {
                assert!(!containment.needs_new_host(host), "{host:?}");
            }
            assert_eq!(containment.is_on(MANAGED), allow_uncontained);
            let external = containment.is_on(BackgroundHost::External);
            assert_eq!(external, applied == Some(true));
        }
    }
}

#[gpui::test]
fn the_choice_waits_for_a_host_of_the_app_and_never_claims_to_be_applied(cx: &mut TestAppContext) {
    let session = test_session(cx, true);
    session.update(cx, |s, cx| {
        s.set_applied_containment(Some(false), cx);
        assert_eq!(s.worker_containment, None, "not on this system");

        s.background = Some(BackgroundMode::new(true));
        s.show_saved_containment(false, None, cx);
        for host in [BackgroundHost::Unknown, BackgroundHost::External] {
            s.set_background_host(host, cx);
            s.set_allow_uncontained(true, cx);
            assert!(!s.worker_containment.unwrap().allow_uncontained, "{host:?}");
        }
        s.set_background_host(MANAGED, cx);
        s.set_applied_containment(Some(false), cx);
        s.set_allow_uncontained(true, cx);
        let chosen = s.worker_containment.unwrap();
        assert_eq!(chosen.applied, Some(false));
        assert!(chosen.needs_new_host(MANAGED));

        s.set_applied_containment(Some(true), cx);
        assert!(!s.worker_containment.unwrap().needs_new_host(MANAGED));
    });
}
