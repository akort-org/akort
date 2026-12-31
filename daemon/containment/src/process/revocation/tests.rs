use super::*;

const ENV: &str = "env-local";

fn id(process_ref: &str, pid: u32, start: u64) -> Identity {
    Identity {
        process_ref: process_ref.into(),
        environment_id: ENV.into(),
        pid,
        start_identity: format!("procfs:{start}"),
    }
}

fn member(identity: Identity, phase: Phase) -> Member {
    Member {
        identity,
        phase,
        observed: None,
    }
}

fn fence(members: Vec<Member>) -> Fence {
    Fence {
        roster: Roster(members),
        ..Fence::default()
    }
}

#[test]
fn only_a_local_identity_not_proven_gone_retries() {
    let gone = member(id("p", 1, 1), Phase::Exited(1));
    assert!(!unproven(&fence(vec![gone.clone()]), ENV));
    for phase in [Phase::Bound, Phase::Alive(1), Phase::Unknown(1)] {
        let local = fence(vec![gone.clone(), member(id("p", 2, 2), phase)]);
        assert!(unproven(&local, ENV), "{phase:?}");
        let mut remote = member(id("p", 2, 2), phase);
        remote.identity.environment_id = "env-studio".into();
        assert!(!unproven(&fence(vec![gone.clone(), remote]), ENV));
    }
    let mut overflow = fence(vec![gone]);
    overflow.overflow = true;
    assert!(!unproven(&overflow, ENV), "overflow parks for the Owner");
    assert!(!unproven(&fence(Vec::new()), ENV));
}

#[test]
fn the_roster_cap_counts_only_new_identities() {
    let mut roster = Roster::default();
    for pid in 0..u32::try_from(MAX_ROSTER).expect("cap fits") {
        assert!(roster.bind(id("p", pid, 1)));
    }
    assert!(
        roster.bind(id("p", 0, 1)),
        "a known identity binds at the cap"
    );
    assert!(!roster.bind(id("p", 0, 2)), "a new one does not");
    assert_eq!(roster.0.len(), MAX_ROSTER);
}

#[test]
fn the_latest_attempt_is_numeric_not_lexical() {
    let attempt = |n: u64| Attempt {
        key: format!("lease_revocation:l:3:{n}"),
        live: false,
        fence: Fence {
            lease_id: "l".into(),
            fence: 3,
            attempt: n,
            ..Fence::default()
        },
    };
    let attempts = vec![attempt(10), attempt(9), attempt(2)];
    assert_eq!(latest(&attempts).map(|a| a.fence.attempt), Some(10));
}

#[test]
fn fence_payloads_round_trip_and_an_incomplete_or_foreign_one_is_refused() {
    let observed = Observed {
        ownership_revision: 2,
        fence: 4,
        attempt: 10,
    };
    let revocation = Fence {
        lease_id: "l".into(),
        fence: 4,
        holder_id: "h".into(),
        attempt: 10,
        backoff: true,
        parked: Some(observed.clone()),
        roster: Roster(vec![Member {
            observed: Some(observed),
            ..member(id("p", 7, 70), Phase::Exited(10))
        }]),
        ..Fence::default()
    };
    let kill = Fence {
        kind: Kind::Kill,
        command_id: "c".into(),
        ..fence(vec![member(id("p", 5, 50), Phase::Bound)])
    };
    for current in [revocation.clone(), kill.clone()] {
        let kind = kind_name(&current);
        let encoded = serde_json::to_value(&current).expect("encode");
        let read = |body: &serde_json::Value| decode(kind, body.to_string().as_bytes());
        assert_eq!(read(&encoded), Some(current));
        let missing = |pointer: &str| {
            let target = encoded.pointer(pointer).and_then(|v| v.as_object());
            for key in target.expect("object").keys() {
                let mut body = encoded.clone();
                let object = body.pointer_mut(pointer).and_then(|v| v.as_object_mut());
                object.expect("object").remove(key);
                assert!(read(&body).is_none(), "{kind} without {pointer}/{key}");
            }
        };
        missing("");
        missing("/roster/0");
        missing("/roster/0/identity");
        for phase in ["Signaling", "Signaled", "Quiescent", "Orphaned"] {
            let mut body = encoded.clone();
            body["roster"][0]["phase"] = serde_json::json!({ phase: 2 });
            assert!(read(&body).is_none(), "{kind} in phase {phase}");
        }
        assert!(decode(kind, b"\x00garbage").is_none());
        assert!(decode(kind, b"{}").is_none());
        assert!(decode(kind, &903_000u32.to_le_bytes()).is_none());
    }
    let refused = |fence: Fence| {
        let body = serde_json::to_vec(&fence).expect("encode");
        assert!(decode(kind_name(&fence), &body).is_none(), "{fence:?}");
    };
    refused(Fence {
        lease_id: String::new(),
        ..revocation
    });
    refused(Fence {
        command_id: String::new(),
        ..kill.clone()
    });
    refused(Fence {
        lease_id: "l".into(),
        ..kill.clone()
    });
    refused(Fence {
        roster: Roster::default(),
        ..kill
    });
}
