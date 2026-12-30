use akort_proto::v1;
use akort_proto::v1::transcript_item::Body;
use akort_providers::pool::SessionKey;

use crate::state::{AgentMeta, DaemonState};
use crate::transcript::test_support::{detached, put_next};

#[test]
fn a_cold_recovery_report_gives_its_two_rows_different_ordinals() {
    let mut state = DaemonState::default();
    let agent = v1::Agent {
        r#ref: Some(v1::Ref {
            kind: "agents".into(),
            id: "a1".into(),
            ..Default::default()
        }),
        thread_id: "t".into(),
        ..Default::default()
    };
    state.tables.agents.insert("a1".into(), agent);
    let meta = AgentMeta::default();
    state.internal.agents.insert("a1".into(), meta);
    let key = SessionKey {
        agent_id: "a1".into(),
        harness_key: "claude".into(),
        provider_key: "claude".into(),
        account_key: "acct".into(),
    };
    detached(&mut state, |tx| {
        put_next(tx, "earlier");
        akort_daemon_mission::mission::report_cold_recovery(tx, &key)?;
        let rows = tx.transcripts().thread_range("t", 0..=u64::MAX);
        let rows = rows.expect("rows");
        let ordinals: Vec<u64> = rows.iter().map(|row| row.ordinal).collect();
        assert_eq!(ordinals, [1, 2, 3], "{rows:?}");
        assert!(matches!(rows[1].body, Some(Body::Text(_))));
        assert!(matches!(rows[2].body, Some(Body::Marker(_))));
        Ok(())
    })
    .expect("run")
    .expect("accepted");
}
