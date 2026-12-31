use akort_ui_session::session::TrayIcon;

use super::*;

fn text(allow_uncontained: bool, applied: Option<bool>, host: BackgroundHost) -> Option<String> {
    let containment = WorkerContainment {
        allow_uncontained,
        applied,
    };
    host_text(containment, host)
}

#[test]
fn a_host_that_differs_says_how_to_apply_the_choice() {
    let managed = |tray| BackgroundHost::Managed { tray };
    let trays = [TrayIcon::Visible, TrayIcon::Pending, TrayIcon::Unavailable];
    for tray in trays {
        let host = managed(tray);
        for allow in [false, true] {
            assert_eq!(text(allow, Some(allow), host), None, "{tray:?}");
            assert_eq!(text(allow, None, host), None, "{tray:?}");
            let how = text(allow, Some(!allow), host).expect("not applied yet");
            let quits = how.contains("choose Quit Akort");
            assert_eq!(quits, tray == TrayIcon::Visible, "{tray:?}");
            assert!(how.ends_with("This stops running agents."));
        }
    }
}

#[test]
fn an_external_host_names_its_flag_and_an_unknown_one_says_nothing() {
    for applied in [None, Some(false)] {
        let how = text(true, applied, BackgroundHost::External).expect("a reason");
        assert!(how.contains("--allow-uncontained-local-workers"));
    }
    let trusted = text(false, Some(true), BackgroundHost::External);
    assert_eq!(trusted.as_deref(), Some("Akort did not start this host."));
    for applied in [None, Some(false), Some(true)] {
        assert_eq!(text(true, applied, BackgroundHost::Unknown), None);
    }
}
