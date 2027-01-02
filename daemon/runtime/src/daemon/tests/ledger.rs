use super::*;

#[test]
fn design_feedback_and_waiver_ledger_bytes_drop_free_text() {
    let revise = v1::ReviseDesignRequest {
        artifact_revision: 1,
        feedback: "token sk-revise-secret".into(),
        ..Default::default()
    };
    let waive = v1::WaiveDesignGateRequest {
        reason: "token sk-waiver-secret".into(),
        ..Default::default()
    };
    for (bytes, secret) in [
        (revise.ledger_bytes(), "sk-revise-secret"),
        (waive.ledger_bytes(), "sk-waiver-secret"),
    ] {
        let bytes = bytes.expect("design commands store redacted bytes");
        assert!(!String::from_utf8_lossy(&bytes).contains(secret));
    }
}

#[test]
fn a_typed_answer_is_not_kept_in_the_receipt() {
    use v1::request_answer::Answer;
    let ledger = |answer| {
        let request = v1::AnswerRequestRequest {
            request_id: "question-1".into(),
            answer: Some(v1::RequestAnswer {
                answer: Some(answer),
            }),
            ..Default::default()
        };
        let bytes = request
            .ledger_bytes()
            .expect("answers store redacted bytes");
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let typed = ledger(Answer::CustomRef(v1::Ref {
        kind: "custom_answer".into(),
        id: "use the key sk-answer-secret".into(),
        ..Default::default()
    }));
    assert!(!typed.contains("sk-answer-secret") && typed.contains("question-1"));
    assert!(ledger(Answer::OptionKey("rebase".into())).contains("rebase"));
}

#[test]
fn mark_done_ledger_bytes_drop_attestation_free_text() {
    let request = v1::MarkDoneRequest {
        attestation: Some(v1::LaneAttestation {
            red_before_green: Some(v1::RedBeforeGreen {
                test_command: "API_KEY=sk-cmd-secret cargo test".into(),
                red_excerpt: "token sk-red-secret".into(),
                green_excerpt: "token sk-green-secret".into(),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let bytes = request
        .ledger_bytes()
        .expect("MarkDone stores redacted bytes");
    let text = String::from_utf8_lossy(&bytes);
    for secret in ["sk-cmd-secret", "sk-red-secret", "sk-green-secret"] {
        assert!(!text.contains(secret), "{secret} reached the receipt");
    }
}

#[test]
fn updater_ledger_bytes_redact_manifest_url_while_idempotency_keeps_it() {
    let url = "https://user:secret@example.com/release.json?sig=abc";
    let check = v1::CheckForUpdateRequest {
        manifest_url: Some(url.into()),
        ..Default::default()
    };
    let policy = v1::SetUpdatePolicyRequest {
        policy: Some(v1::UpdatePolicy {
            manifest_url: Some(url.into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    for ledger in [check.ledger_bytes(), policy.ledger_bytes()] {
        let bytes = ledger.expect("updater commands store redacted bytes");
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("sig=abc"), "{text}");
        assert!(!text.contains("example.com"), "{text}");
    }
    assert!(
        String::from_utf8_lossy(&check.idempotency_bytes()).contains(url),
        "CheckForUpdate idempotency bytes must keep the original manifest_url"
    );
    assert!(
        String::from_utf8_lossy(&policy.idempotency_bytes()).contains(url),
        "SetUpdatePolicy idempotency bytes must keep the original manifest_url"
    );
}

#[test]
fn account_source_ledger_bytes_drop_every_credential_field() {
    let source = Some(v1::AccountSource {
        label: "kept-label".into(),
        base_url: Some("https://u:sk-url-secret@llm.example.test".into()),
        secret_ref: Some("sk-management-secret".into()),
        client_key_ref: Some("sk-client-secret".into()),
        ..Default::default()
    });
    let add = v1::AddAccountSourceRequest {
        source: source.clone(),
        ..Default::default()
    };
    let update = v1::UpdateAccountSourceRequest {
        source,
        ..Default::default()
    };
    for ledger in [add.ledger_bytes(), update.ledger_bytes()] {
        let bytes = ledger.expect("account source commands store redacted bytes");
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("kept-label"), "{text}");
        for secret in ["sk-url-secret", "sk-management-secret", "sk-client-secret"] {
            assert!(!text.contains(secret), "{secret} reached the receipt");
        }
    }
}

#[test]
fn ledger_scrub_persists_no_part_of_a_secret_bearing_field() {
    for input in [
        "https://llm.example.test:8443",
        "https://u:sk-key@llm.example.test",
        "https://alice:sk-test-secret",
        "https://llm.example.test\\sk-key",
        "https://h%2Fsk-key",
        "sk-test-secret:metadata",
        "vault:llm/key",
        "pasted-key",
    ] {
        let mut value = input.to_owned();
        ledger_scrub::field(&mut value);
        assert_eq!(value, ledger_scrub::REDACTED, "{input}");
    }
}
