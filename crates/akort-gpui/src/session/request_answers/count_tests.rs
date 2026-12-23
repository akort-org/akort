//! The badge count follows an answer from the moment the host accepts it, ahead of the store.

use std::sync::Arc;

use gpui::{Entity, TestAppContext};

use super::SentAnswer;
use crate::session::DesktopSession;
use crate::v1;
use crate::views::shell::OpenRequests;
use crate::views::test_support::test_session;

fn request(id: &str, revision: u64, resolved: bool) -> v1::OwnerRequest {
    v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            id: id.to_owned(),
            kind: "requests".to_owned(),
            revision,
            ..Default::default()
        }),
        resolution: resolved.then(Default::default),
        ..Default::default()
    }
}

struct Harness<'a> {
    session: Entity<DesktopSession>,
    cx: &'a mut TestAppContext,
    count: OpenRequests,
}

impl Harness<'_> {
    fn publish(&mut self, rows: [v1::OwnerRequest; 2]) {
        self.session.update(self.cx, |session, cx| {
            let mut next = (*session.snapshot).clone();
            next.revision += 1_000_000;
            let rows = rows.map(|row| (row.r#ref.clone().unwrap_or_default().id, row));
            next.requests = Arc::new(rows.into_iter().collect());
            session.receive_store_snapshot(Arc::new(next), cx);
        });
    }

    fn assert_open(&self, expected: usize, step: &str) {
        self.session.read_with(self.cx, |session, _| {
            assert_eq!(session.owner_requests().len(), expected, "{step}");
            assert_eq!(self.count.count(session), expected, "{step}");
        });
    }
}

#[gpui::test]
fn the_count_matches_the_open_requests_at_every_step(cx: &mut TestAppContext) {
    let session = test_session(cx, true);
    session.update(cx, |session, _| session.detach_store_feed());
    let mut h = Harness {
        session,
        cx,
        count: OpenRequests::default(),
    };
    h.publish([request("one", 1, false), request("two", 1, false)]);
    h.assert_open(2, "both open");

    h.session.update(h.cx, |session, _| {
        let receipt = v1::Receipt::default();
        session.record_accepted("one", &SentAnswer::DenyModel, &receipt);
    });
    h.assert_open(1, "one accepted, the store still has it open");

    h.publish([request("one", 1, false), request("two", 1, false)]);
    h.assert_open(1, "an older row published again");

    h.publish([request("one", 2, true), request("two", 1, false)]);
    h.assert_open(1, "the store caught up");

    h.publish([request("one", 2, true), request("two", 2, true)]);
    h.assert_open(0, "the other resolved elsewhere");

    h.publish([request("one", 2, true), request("two", 3, false)]);
    h.assert_open(1, "open again");
    h.session
        .update(h.cx, |session, _| session.capture_home_zero = true);
    h.assert_open(0, "the home-zero capture");
}
