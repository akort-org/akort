// SPDX-License-Identifier: AGPL-3.0-only

use akort_proto::{
    ConversionError, MAX_ARTIFACT_CHUNK_BYTES, MAX_ATTACHMENT_METADATA_BYTES,
    MAX_ATTACHMENTS_PER_ITEM, MAX_DESIGN_WAIVER_REASON_BYTES, MAX_DIFFSTAT_BYTES,
    MAX_SECRET_REF_BYTES, MAX_TEST_COMMAND_BYTES, MAX_TEST_EXCERPT_BYTES, MAX_TEST_IDS_JSON_BYTES,
    MAX_TRANSCRIPT_READ_ITEMS, MAX_TRANSCRIPT_READ_TOKENS, design_path_stem, v1,
    validate_account_source, validate_attach_design, validate_attachments,
    validate_lane_attestation, validate_model_approval_policy, validate_red_before_green,
    validate_transcript_read, validate_waive_design_gate,
};
use akort_proto::{
    MAX_ACCOUNT_BASE_URL_BYTES, MAX_ACCOUNT_HOME_PATH_BYTES, MAX_PROVIDER_ACCOUNT_ID_BYTES,
    MAX_WITNESS_DIGEST_BYTES, validate_approve_model, validate_model_approval_binding,
};
use akort_proto::{
    MAX_STAGE_IMPORT_SELECTED_ITEMS, validate_approve_design, validate_bind_tab,
    validate_browser_origin, validate_create_thread_read_grant, validate_revise_design,
    validate_stage_import, validate_tab_binding,
};
use prost::Message;

const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn attachment(id: &str) -> v1::Attachment {
    v1::Attachment {
        id: id.into(),
        media_type: "image/png".into(),
        byte_size: 4_096,
        sha256: DIGEST.into(),
        name: "shot.png".into(),
        width: Some(800),
        height: Some(600),
        artifact: Some(v1::Ref {
            kind: "artifact".into(),
            id: format!("art-{id}"),
            ..Default::default()
        }),
    }
}

#[test]
fn attachment_limits_are_the_contract_values() {
    assert_eq!(MAX_ATTACHMENTS_PER_ITEM, 16);
    assert_eq!(MAX_ATTACHMENT_METADATA_BYTES, 1_024);
    assert_eq!(MAX_TRANSCRIPT_READ_TOKENS, 2_000);
    assert_eq!(MAX_TRANSCRIPT_READ_ITEMS, 64);
    assert_eq!(MAX_TEST_EXCERPT_BYTES, 4_096);
    assert_eq!(MAX_TEST_COMMAND_BYTES, 4_096);
    assert_eq!(MAX_TEST_IDS_JSON_BYTES, 65_536);
    assert_eq!(MAX_DIFFSTAT_BYTES, 16_384);
    assert_eq!(MAX_SECRET_REF_BYTES, 512);
    assert_eq!(MAX_DESIGN_WAIVER_REASON_BYTES, 1_024);
    assert_eq!(MAX_ARTIFACT_CHUNK_BYTES, 256 * 1024);
}

#[test]
fn attachments_within_limits_pass_and_round_trip_through_transcript_items() {
    let attachments: Vec<_> = (0..MAX_ATTACHMENTS_PER_ITEM)
        .map(|i| attachment(&format!("a{i}")))
        .collect();
    assert_eq!(validate_attachments(&attachments), Ok(()));
    let item = v1::TranscriptItem {
        thread_id: "t".into(),
        ordinal: 3,
        attachments: attachments.clone(),
        ..Default::default()
    };
    let decoded = v1::TranscriptItem::decode(item.encode_to_vec().as_slice()).unwrap();
    assert_eq!(decoded.attachments, attachments);
    let event = v1::Event {
        change: Some(v1::event::Change::TranscriptItem(item.clone())),
        ..Default::default()
    };
    let decoded = v1::Event::decode(event.encode_to_vec().as_slice()).unwrap();
    assert_eq!(
        decoded.change,
        Some(v1::event::Change::TranscriptItem(item))
    );
}

#[test]
fn too_many_attachments_are_rejected() {
    let attachments: Vec<_> = (0..=MAX_ATTACHMENTS_PER_ITEM)
        .map(|i| attachment(&format!("a{i}")))
        .collect();
    assert_eq!(
        validate_attachments(&attachments),
        Err(ConversionError::AboveMaximum {
            field: "attachments",
            value: (MAX_ATTACHMENTS_PER_ITEM + 1) as u64,
            max: MAX_ATTACHMENTS_PER_ITEM as u64,
        })
    );
}

#[test]
fn oversized_attachment_metadata_is_rejected() {
    let mut big = attachment("a");
    big.name = "n".repeat(MAX_ATTACHMENT_METADATA_BYTES);
    let size = big.encoded_len() as u64;
    assert_eq!(
        validate_attachments(&[big]),
        Err(ConversionError::AboveMaximum {
            field: "attachments.metadata_bytes",
            value: size,
            max: MAX_ATTACHMENT_METADATA_BYTES as u64,
        })
    );
}

#[test]
fn attachment_identity_digest_and_artifact_are_required() {
    let mut missing_id = attachment("a");
    missing_id.id.clear();
    assert_eq!(
        validate_attachments(&[missing_id]),
        Err(ConversionError::Missing {
            field: "attachments.id"
        })
    );
    let mut missing_type = attachment("a");
    missing_type.media_type.clear();
    assert_eq!(
        validate_attachments(&[missing_type]),
        Err(ConversionError::Missing {
            field: "attachments.media_type"
        })
    );
    let mut no_artifact = attachment("a");
    no_artifact.artifact = None;
    assert_eq!(
        validate_attachments(&[no_artifact]),
        Err(ConversionError::Missing {
            field: "attachments.artifact"
        })
    );
    for bad in ["", "sha256:00", &DIGEST.to_uppercase(), &DIGEST[1..]] {
        let mut digest = attachment("a");
        digest.sha256 = bad.into();
        assert!(
            matches!(
                validate_attachments(&[digest]),
                Err(ConversionError::Invalid {
                    field: "attachments.sha256",
                    ..
                })
            ),
            "{bad:?} must be rejected"
        );
    }
    let duplicate = [attachment("a"), attachment("a")];
    assert!(matches!(
        validate_attachments(&duplicate),
        Err(ConversionError::Invalid {
            field: "attachments.id",
            ..
        })
    ));
}

#[test]
fn transcript_read_bounds_cap_tokens_items_and_tail() {
    let ok = v1::TranscriptReadBounds {
        start: Some(v1::transcript_read_bounds::Start::Tail(
            MAX_TRANSCRIPT_READ_ITEMS,
        )),
        max_tokens: Some(MAX_TRANSCRIPT_READ_TOKENS),
        max_items: Some(MAX_TRANSCRIPT_READ_ITEMS),
    };
    assert_eq!(validate_transcript_read(&ok), Ok(()));
    assert_eq!(
        validate_transcript_read(&v1::TranscriptReadBounds::default()),
        Ok(())
    );
    let after = v1::TranscriptReadBounds {
        start: Some(v1::transcript_read_bounds::Start::AfterOrdinal(41)),
        ..Default::default()
    };
    assert_eq!(validate_transcript_read(&after), Ok(()));

    let tokens = v1::TranscriptReadBounds {
        max_tokens: Some(MAX_TRANSCRIPT_READ_TOKENS + 1),
        ..Default::default()
    };
    assert_eq!(
        validate_transcript_read(&tokens),
        Err(ConversionError::AboveMaximum {
            field: "max_tokens",
            value: 2_001,
            max: 2_000
        })
    );
    let items = v1::TranscriptReadBounds {
        max_items: Some(MAX_TRANSCRIPT_READ_ITEMS + 1),
        ..Default::default()
    };
    assert_eq!(
        validate_transcript_read(&items),
        Err(ConversionError::AboveMaximum {
            field: "max_items",
            value: 65,
            max: 64
        })
    );
    let tail = v1::TranscriptReadBounds {
        start: Some(v1::transcript_read_bounds::Start::Tail(
            MAX_TRANSCRIPT_READ_ITEMS + 1,
        )),
        ..Default::default()
    };
    assert_eq!(
        validate_transcript_read(&tail),
        Err(ConversionError::AboveMaximum {
            field: "tail",
            value: 65,
            max: 64
        })
    );
    for zero in [
        v1::TranscriptReadBounds {
            max_tokens: Some(0),
            ..Default::default()
        },
        v1::TranscriptReadBounds {
            max_items: Some(0),
            ..Default::default()
        },
        v1::TranscriptReadBounds {
            start: Some(v1::transcript_read_bounds::Start::Tail(0)),
            ..Default::default()
        },
    ] {
        assert!(matches!(
            validate_transcript_read(&zero),
            Err(ConversionError::BelowMinimum { min: 1, .. })
        ));
    }
}

fn red_before_green() -> v1::RedBeforeGreen {
    v1::RedBeforeGreen {
        test_command: "cargo test -p akort-proto".into(),
        test_ids: vec!["wave4_limits::red".into()],
        red_at_sha: "a".repeat(40),
        red_exit_code: 101,
        red_output_digest: DIGEST.into(),
        red_excerpt: "assertion failed".into(),
        green_at_sha: "b".repeat(40),
        green_exit_code: 0,
        green_output_digest: DIGEST.into(),
        green_excerpt: "test result: ok".into(),
    }
}

#[test]
fn red_before_green_requires_a_real_failure_then_a_pass_with_bounded_excerpts() {
    assert_eq!(validate_red_before_green(&red_before_green()), Ok(()));
    let mut boundary = red_before_green();
    boundary.red_excerpt = "x".repeat(MAX_TEST_EXCERPT_BYTES);
    boundary.green_excerpt = "y".repeat(MAX_TEST_EXCERPT_BYTES);
    assert_eq!(validate_red_before_green(&boundary), Ok(()));

    let mut red_long = red_before_green();
    red_long.red_excerpt = "é".repeat(MAX_TEST_EXCERPT_BYTES / 2 + 1);
    assert_eq!(
        validate_red_before_green(&red_long),
        Err(ConversionError::AboveMaximum {
            field: "red_excerpt",
            value: 4_098,
            max: 4_096
        })
    );
    let mut green_long = red_before_green();
    green_long.green_excerpt = "y".repeat(MAX_TEST_EXCERPT_BYTES + 1);
    assert_eq!(
        validate_red_before_green(&green_long),
        Err(ConversionError::AboveMaximum {
            field: "green_excerpt",
            value: 4_097,
            max: 4_096
        })
    );
    let mut never_red = red_before_green();
    never_red.red_exit_code = 0;
    assert!(matches!(
        validate_red_before_green(&never_red),
        Err(ConversionError::Invalid {
            field: "red_exit_code",
            ..
        })
    ));
    let mut never_green = red_before_green();
    never_green.green_exit_code = 1;
    assert!(matches!(
        validate_red_before_green(&never_green),
        Err(ConversionError::Invalid {
            field: "green_exit_code",
            ..
        })
    ));
    let mut no_command = red_before_green();
    no_command.test_command.clear();
    assert_eq!(
        validate_red_before_green(&no_command),
        Err(ConversionError::Missing {
            field: "test_command"
        })
    );
    let mut long_command = red_before_green();
    long_command.test_command = "c".repeat(MAX_TEST_COMMAND_BYTES + 1);
    assert_eq!(
        validate_red_before_green(&long_command),
        Err(ConversionError::AboveMaximum {
            field: "test_command",
            value: 4_097,
            max: 4_096
        })
    );
    let mut no_digest = red_before_green();
    no_digest.green_output_digest.clear();
    assert_eq!(
        validate_red_before_green(&no_digest),
        Err(ConversionError::Missing {
            field: "green_output_digest"
        })
    );
    let mut sha256_commit = red_before_green();
    sha256_commit.green_at_sha = "c".repeat(64);
    assert_eq!(validate_red_before_green(&sha256_commit), Ok(()));
    for bad in [
        String::new(),
        "a".repeat(39),
        "a".repeat(41),
        "A".repeat(40),
        "g".repeat(40),
    ] {
        let mut red = red_before_green();
        red.red_at_sha = bad.clone();
        assert!(
            matches!(
                validate_red_before_green(&red),
                Err(ConversionError::Invalid {
                    field: "red_at_sha",
                    ..
                })
            ),
            "red_at_sha {bad:?}"
        );
        let mut green = red_before_green();
        green.green_at_sha = bad.clone();
        assert!(
            matches!(
                validate_red_before_green(&green),
                Err(ConversionError::Invalid {
                    field: "green_at_sha",
                    ..
                })
            ),
            "green_at_sha {bad:?}"
        );
    }
}

#[test]
fn test_ids_are_capped_by_their_compact_json_size() {
    let mut fits = red_before_green();
    fits.test_ids = vec!["t".repeat(MAX_TEST_IDS_JSON_BYTES - 4)];
    assert_eq!(validate_red_before_green(&fits), Ok(()));
    let mut over = red_before_green();
    over.test_ids = vec!["t".repeat(MAX_TEST_IDS_JSON_BYTES - 3)];
    assert_eq!(
        validate_red_before_green(&over),
        Err(ConversionError::AboveMaximum {
            field: "test_ids",
            value: 65_537,
            max: 65_536
        })
    );
    let mut escaped = red_before_green();
    escaped.test_ids = vec!["\"".repeat(MAX_TEST_IDS_JSON_BYTES / 2), "\u{1}".into()];
    let brackets_quotes_comma = 2 + 2 + 2 + 1;
    assert_eq!(
        validate_red_before_green(&escaped),
        Err(ConversionError::AboveMaximum {
            field: "test_ids",
            value: 65_536 + 6 + brackets_quotes_comma,
            max: 65_536
        })
    );
}

fn attestation() -> v1::LaneAttestation {
    v1::LaneAttestation {
        head_sha: "d".repeat(40),
        diffstat: " 2 files changed, 10 insertions(+)".into(),
        tests_passed: 8,
        tests_failed: 0,
        recorded_at: None,
        red_before_green: Some(red_before_green()),
    }
}

#[test]
fn lane_attestation_mirrors_the_witness_checks() {
    assert_eq!(validate_lane_attestation(&attestation()), Ok(()));
    let mut without_record = attestation();
    without_record.red_before_green = None;
    assert_eq!(validate_lane_attestation(&without_record), Ok(()));
    let mut head = attestation();
    head.head_sha = "z".repeat(40);
    assert!(matches!(
        validate_lane_attestation(&head),
        Err(ConversionError::Invalid {
            field: "head_sha",
            ..
        })
    ));
    let mut diffstat = attestation();
    diffstat.diffstat = "d".repeat(MAX_DIFFSTAT_BYTES + 1);
    assert_eq!(
        validate_lane_attestation(&diffstat),
        Err(ConversionError::AboveMaximum {
            field: "diffstat",
            value: 16_385,
            max: 16_384
        })
    );
    let mut nested = attestation();
    nested.red_before_green.as_mut().unwrap().red_exit_code = 0;
    assert!(matches!(
        validate_lane_attestation(&nested),
        Err(ConversionError::Invalid {
            field: "red_exit_code",
            ..
        })
    ));
}

fn source(kind: v1::AccountSourceKind, owner: v1::AccountRefreshOwner) -> v1::AccountSource {
    v1::AccountSource {
        r#ref: Some(v1::Ref {
            kind: "account".into(),
            id: "acct-1".into(),
            ..Default::default()
        }),
        kind: Some(kind as i32),
        harness_key: "claude".into(),
        label: "Work".into(),
        priority: 0,
        enabled: true,
        base_url: None,
        secret_ref: None,
        upstream_identity: "me@example.test".into(),
        refresh_owner: Some(owner as i32),
        home_path: None,
        generation: 1,
        ..Default::default()
    }
}

#[test]
fn account_sources_mirror_the_pool_checks() {
    use v1::{AccountRefreshOwner as Owner, AccountSourceKind as Kind};
    let mut local = source(Kind::Local, Owner::LocalHarness);
    local.home_path = Some("/state/accounts/claude/acct-1".into());
    assert_eq!(validate_account_source(&local), Ok(()));
    let mut cliproxy = source(Kind::Cliproxy, Owner::Cliproxy);
    cliproxy.base_url = Some("https://proxy.example.test".into());
    cliproxy.secret_ref = Some("keychain:akort/cliproxy".into());
    assert_eq!(validate_account_source(&cliproxy), Ok(()));
    let mut custom = source(Kind::Custom, Owner::None);
    custom.base_url = Some("http://127.0.0.1:8000/v1".into());
    custom.secret_ref = Some("vault:llm/key".into());
    assert_eq!(validate_account_source(&custom), Ok(()));
    let mut keyless_custom = custom.clone();
    keyless_custom.secret_ref = None;
    assert_eq!(validate_account_source(&keyless_custom), Ok(()));

    let invalid = |source: &v1::AccountSource, field: &str| {
        assert!(
            matches!(validate_account_source(source), Err(ConversionError::Invalid { field: f, .. } | ConversionError::Missing { field: f }) if f == field),
            "{field}: {:?}",
            validate_account_source(source)
        );
    };
    let mut wrong_owner = local.clone();
    wrong_owner.refresh_owner = Some(Owner::Cliproxy as i32);
    invalid(&wrong_owner, "refresh_owner");
    let mut custom_owned = custom.clone();
    custom_owned.refresh_owner = Some(Owner::LocalHarness as i32);
    invalid(&custom_owned, "refresh_owner");
    let mut homeless = local.clone();
    homeless.home_path = None;
    invalid(&homeless, "home_path");
    let mut remote_home = custom.clone();
    remote_home.home_path = Some("/x".into());
    invalid(&remote_home, "home_path");
    let mut local_url = local.clone();
    local_url.base_url = Some("https://x".into());
    invalid(&local_url, "base_url");
    let mut secretless_proxy = cliproxy.clone();
    secretless_proxy.secret_ref = None;
    invalid(&secretless_proxy, "secret_ref");
    for raw in [
        "sk-ant-raw-key",
        "keychain:",
        "env:KEY",
        &format!("vault:{}", "k".repeat(MAX_SECRET_REF_BYTES)),
    ] {
        let mut leaked = custom.clone();
        leaked.secret_ref = Some(raw.into());
        invalid(&leaked, "secret_ref");
    }
    let mut anonymous = local.clone();
    anonymous.upstream_identity.clear();
    invalid(&anonymous, "upstream_identity");
    let mut providerless = local.clone();
    providerless.harness_key.clear();
    invalid(&providerless, "harness_key");
    let mut unknown = local.clone();
    unknown.kind = Some(9);
    assert_eq!(
        validate_account_source(&unknown),
        Err(ConversionError::UnknownEnum {
            field: "kind",
            value: 9
        })
    );
    let mut ownerless = local.clone();
    ownerless.refresh_owner = None;
    assert_eq!(
        validate_account_source(&ownerless),
        Err(ConversionError::Missing {
            field: "refresh_owner"
        })
    );
}

#[test]
fn model_approval_policies_are_keyed_by_role_and_model_with_a_percent_floor() {
    let policy = |role: &str, model: &str, pct: Option<u32>| v1::ModelApprovalPolicy {
        role_key: role.into(),
        model_key: model.into(),
        require_owner_approval: true,
        min_remaining_quota_pct: pct,
        policy_revision: 1,
    };
    assert_eq!(
        validate_model_approval_policy(&policy("implementer", "gpt-6.3-astra", Some(100))),
        Ok(())
    );
    assert_eq!(
        validate_model_approval_policy(&policy("implementer", "gpt-6.3-astra", None)),
        Ok(())
    );
    assert_eq!(
        validate_model_approval_policy(&policy("implementer", "gpt-6.3-astra", Some(101))),
        Err(ConversionError::AboveMaximum {
            field: "min_remaining_quota_pct",
            value: 101,
            max: 100
        })
    );
    assert_eq!(
        validate_model_approval_policy(&policy("", "m", None)),
        Err(ConversionError::Missing { field: "role_key" })
    );
    assert_eq!(
        validate_model_approval_policy(&policy("r", "", None)),
        Err(ConversionError::Missing { field: "model_key" })
    );
}

#[test]
fn design_waivers_need_a_bounded_reason() {
    let waive = |reason: String| v1::WaiveDesignGateRequest { meta: None, reason };
    assert_eq!(validate_waive_design_gate(&waive("hotfix".into())), Ok(()));
    assert_eq!(
        validate_waive_design_gate(&waive("r".repeat(MAX_DESIGN_WAIVER_REASON_BYTES))),
        Ok(())
    );
    assert_eq!(
        validate_waive_design_gate(&waive(String::new())),
        Err(ConversionError::Missing { field: "reason" })
    );
    assert_eq!(
        validate_waive_design_gate(&waive("r".repeat(MAX_DESIGN_WAIVER_REASON_BYTES + 1))),
        Err(ConversionError::AboveMaximum {
            field: "reason",
            value: 1_025,
            max: 1_024
        })
    );
}

#[test]
fn attach_design_accepts_a_relative_design_file_or_an_external_ref() {
    use v1::attach_design_request::Source;
    let request = |source: Option<Source>, digest: &str| v1::AttachDesignRequest {
        meta: None,
        source,
        content_digest: digest.into(),
    };
    for (good, stem) in [
        ("ui/home.akd", "home"),
        ("ui/home.akdesign", "home"),
        ("home.v2.fig", "home.v2"),
    ] {
        assert_eq!(design_path_stem(good), Some(stem));
        let attach = request(Some(Source::Path(good.into())), DIGEST);
        assert_eq!(validate_attach_design(&attach), Ok(()), "{good:?}");
    }
    for bad in [
        "ui/home.json",
        "ui/home.akort.design.json",
        "x.akd.json",
        "x.AKD",
        "x.akd/",
        ".akd",
        "dir/.fig",
    ] {
        assert_eq!(design_path_stem(bad), None, "{bad:?}");
    }
    assert_eq!(
        validate_attach_design(&request(
            Some(Source::ExternalRef("figma:file/abc.fig".into())),
            DIGEST
        )),
        Ok(())
    );
    assert_eq!(
        validate_attach_design(&request(None, DIGEST)),
        Err(ConversionError::Missing { field: "source" })
    );
    for bad in [
        "ui/home.json",
        "ui/home.akort.design.json",
        "x.akd.json",
        "x.AKD",
        ".akd",
        "dir/.fig",
        "/abs/home.akd",
        "../up.akdesign",
        "a/../b.fig",
    ] {
        assert!(
            matches!(
                validate_attach_design(&request(Some(Source::Path(bad.into())), DIGEST)),
                Err(ConversionError::Invalid { field: "path", .. })
            ),
            "{bad:?} must be rejected"
        );
    }
    assert_eq!(
        validate_attach_design(&request(Some(Source::ExternalRef(String::new())), DIGEST)),
        Err(ConversionError::Missing {
            field: "external_ref"
        })
    );
    assert!(matches!(
        validate_attach_design(&request(Some(Source::Path("ui/home.akd".into())), "nope")),
        Err(ConversionError::Invalid {
            field: "content_digest",
            ..
        })
    ));
}

#[test]
fn witness_digests_share_the_128_byte_column_bound() {
    assert_eq!(MAX_WITNESS_DIGEST_BYTES, 128);
    let mut fits = red_before_green();
    fits.red_output_digest = "r".repeat(MAX_WITNESS_DIGEST_BYTES);
    fits.green_output_digest = "g".repeat(MAX_WITNESS_DIGEST_BYTES);
    assert_eq!(validate_red_before_green(&fits), Ok(()));
    let mut red = red_before_green();
    red.red_output_digest = "r".repeat(MAX_WITNESS_DIGEST_BYTES + 1);
    assert_eq!(
        validate_red_before_green(&red),
        Err(ConversionError::AboveMaximum {
            field: "red_output_digest",
            value: 129,
            max: 128
        })
    );
    let mut green = red_before_green();
    green.green_output_digest = "é".repeat(65);
    assert_eq!(
        validate_red_before_green(&green),
        Err(ConversionError::AboveMaximum {
            field: "green_output_digest",
            value: 130,
            max: 128
        })
    );
}

fn account_field_error(source: &v1::AccountSource) -> Option<&'static str> {
    match validate_account_source(source) {
        Ok(()) => None,
        Err(
            ConversionError::Invalid { field, .. }
            | ConversionError::Missing { field }
            | ConversionError::AboveMaximum { field, .. },
        ) => Some(field),
        Err(other) => panic!("unexpected {other:?}"),
    }
}

#[test]
fn account_sources_mirror_the_0012_url_home_and_provider_checks() {
    use v1::{AccountRefreshOwner as Owner, AccountSourceKind as Kind};
    assert_eq!(MAX_ACCOUNT_BASE_URL_BYTES, 2_048);
    assert_eq!(MAX_ACCOUNT_HOME_PATH_BYTES, 4_096);
    assert_eq!(MAX_PROVIDER_ACCOUNT_ID_BYTES, 256);
    let mut custom = source(Kind::Custom, Owner::None);
    custom.base_url = Some("http://127.0.0.1:8000/v1".into());
    assert_eq!(account_field_error(&custom), None);
    let mut cliproxy = source(Kind::Cliproxy, Owner::Cliproxy);
    cliproxy.secret_ref = Some("vault:proxy".into());
    cliproxy.base_url = None;
    assert_eq!(
        account_field_error(&cliproxy),
        Some("base_url"),
        "cliproxy needs a base_url"
    );
    let mut urlless = custom.clone();
    urlless.base_url = None;
    assert_eq!(
        account_field_error(&urlless),
        Some("base_url"),
        "custom needs a base_url"
    );
    let long_url = format!("https://h/{}", "p".repeat(MAX_ACCOUNT_BASE_URL_BYTES));
    for bad in [
        "ftp://host/v1",
        "https://",
        "http://",
        "HTTPS://host",
        "https://user:sk-ant-pasted@proxy.example.test",
        "https://proxy.example.test/v1?key=sk-ant-pasted",
        "https://proxy.example.test/v1#sk-ant-pasted",
        long_url.as_str(),
    ] {
        let mut url = custom.clone();
        url.base_url = Some(bad.into());
        assert_eq!(account_field_error(&url), Some("base_url"), "{bad:?}");
    }
    let mut max_url = custom.clone();
    max_url.base_url = Some(format!(
        "https://h/{}",
        "p".repeat(MAX_ACCOUNT_BASE_URL_BYTES - 10)
    ));
    assert_eq!(account_field_error(&max_url), None);

    let mut local = source(Kind::Local, Owner::LocalHarness);
    for bad in [
        "/a\0b".to_owned(),
        format!("/{}", "h".repeat(MAX_ACCOUNT_HOME_PATH_BYTES)),
        "relative/home".to_owned(),
    ] {
        let mut home = local.clone();
        home.home_path = Some(bad);
        assert_eq!(account_field_error(&home), Some("home_path"));
    }
    local.home_path = Some(format!("/{}", "h".repeat(MAX_ACCOUNT_HOME_PATH_BYTES - 1)));
    assert_eq!(account_field_error(&local), None);

    let mut long_identity = custom.clone();
    long_identity.upstream_identity = "i".repeat(MAX_PROVIDER_ACCOUNT_ID_BYTES + 1);
    assert_eq!(
        account_field_error(&long_identity),
        Some("upstream_identity")
    );
    for provider in ["claude", "codex", "antigravity", "opencode", "local_v1"] {
        let mut known = custom.clone();
        known.harness_key = provider.into();
        assert_eq!(account_field_error(&known), None, "{provider}");
    }
    let mut unknown_provider = custom.clone();
    unknown_provider.harness_key = "gemini".into();
    assert_eq!(account_field_error(&unknown_provider), Some("harness_key"));
}

fn binding() -> v1::ModelApprovalBinding {
    v1::ModelApprovalBinding {
        route_spec: "implementer/primary".into(),
        selected_model: "gpt-6.3-astra".into(),
        reasoning_effort: "high".into(),
        account_id: "acct-1".into(),
        account_generation: 1,
        policy_revision: 1,
        role_key: "implementer".into(),
    }
}

#[test]
fn approval_bindings_validate_the_full_tuple() {
    assert_eq!(validate_model_approval_binding(&binding()), Ok(()));
    type Mutation = fn(&mut v1::ModelApprovalBinding);
    let cases: [(Mutation, ConversionError); 7] = [
        (
            |b| b.role_key.clear(),
            ConversionError::Missing {
                field: "binding.role_key",
            },
        ),
        (
            |b| b.route_spec.clear(),
            ConversionError::Missing {
                field: "binding.route_spec",
            },
        ),
        (
            |b| b.selected_model.clear(),
            ConversionError::Missing {
                field: "binding.selected_model",
            },
        ),
        (
            |b| b.reasoning_effort.clear(),
            ConversionError::Missing {
                field: "binding.reasoning_effort",
            },
        ),
        (
            |b| b.account_id.clear(),
            ConversionError::Missing {
                field: "binding.account_id",
            },
        ),
        (
            |b| b.account_generation = 0,
            ConversionError::BelowMinimum {
                field: "binding.account_generation",
                value: 0,
                min: 1,
            },
        ),
        (
            |b| b.policy_revision = 0,
            ConversionError::BelowMinimum {
                field: "binding.policy_revision",
                value: 0,
                min: 1,
            },
        ),
    ];
    for (mutate, expected) in cases {
        let mut broken = binding();
        mutate(&mut broken);
        assert_eq!(validate_model_approval_binding(&broken), Err(expected));
    }

    let approve =
        |request_id: &str, binding: Option<v1::ModelApprovalBinding>| v1::ApproveModelRequest {
            meta: None,
            request_id: request_id.into(),
            binding,
        };
    assert_eq!(
        validate_approve_model(&approve("req-1", Some(binding()))),
        Ok(())
    );
    assert_eq!(
        validate_approve_model(&approve("", Some(binding()))),
        Err(ConversionError::Missing {
            field: "request_id"
        })
    );
    assert_eq!(
        validate_approve_model(&approve("req-1", None)),
        Err(ConversionError::Missing { field: "binding" })
    );
    let mut stale = binding();
    stale.account_generation = 0;
    assert!(validate_approve_model(&approve("req-1", Some(stale))).is_err());
}

#[test]
fn account_epochs_and_refs_mirror_0012_exactly() {
    use v1::{AccountRefreshOwner as Owner, AccountSourceKind as Kind};
    let mut custom = source(Kind::Custom, Owner::None);
    custom.base_url = Some("https://llm.example.test/v1".into());
    custom.secret_ref = Some("vault:llm".into());
    assert_eq!(account_field_error(&custom), None);
    let mut fresh = custom.clone();
    fresh.generation = 0;
    assert_eq!(
        validate_account_source(&fresh),
        Err(ConversionError::BelowMinimum {
            field: "generation",
            value: 0,
            min: 1
        })
    );
    for bad in [
        "keychain:a\0b",
        "vault:\0",
        "keychain:a\nb",
        "vault:\u{1b}[31m",
        "keychain:\u{7f}",
    ] {
        let mut leaked = custom.clone();
        leaked.secret_ref = Some(bad.into());
        assert_eq!(account_field_error(&leaked), Some("secret_ref"), "{bad:?}");
    }
    for bad in [
        "https://llm.example.test/v1\n",
        "https://llm\0.example.test",
        "https://llm.example.test/a b",
    ] {
        let mut url = custom.clone();
        url.base_url = Some(bad.into());
        assert_eq!(account_field_error(&url), Some("base_url"), "{bad:?}");
    }

    let policy = v1::ModelApprovalPolicy {
        role_key: "implementer".into(),
        model_key: "m".into(),
        require_owner_approval: true,
        min_remaining_quota_pct: None,
        policy_revision: 0,
    };
    assert_eq!(
        validate_model_approval_policy(&policy),
        Err(ConversionError::BelowMinimum {
            field: "policy_revision",
            value: 0,
            min: 1
        })
    );
}

#[test]
fn base_url_authority_and_port_are_plain_host_and_port() {
    use v1::{AccountRefreshOwner as Owner, AccountSourceKind as Kind};
    let with_url = |url: &str| {
        let mut custom = source(Kind::Custom, Owner::None);
        custom.base_url = Some(url.into());
        account_field_error(&custom)
    };
    for good in [
        "https://proxy.example.test",
        "http://127.0.0.1:8000/v1",
        "https://[::1]/v1",
        "https://[::1]:8443/v1",
        "https://[2001:db8::1]:443/v1",
        "https://localhost:65535",
        "https://h/p",
    ] {
        assert_eq!(with_url(good), None, "{good:?}");
    }
    for bad in [
        "https://host:sk-ant-raw/v1",
        "https://host:sk-123",
        "https://host:8080:sk-raw",
        "https://host:/v1",
        "https://host:abc",
        "https://host:0/v1",
        "https://host:08080/v1",
        "https://host:65536/v1",
        "https://host:99999/v1",
        "https://:8080/v1",
        "https:///v1",
        "https://[::1]:sk-raw/v1",
        "https://[::1]:0/v1",
        "https://[::1]extra/v1",
        "https://[::1/v1",
        "https://[]/v1",
        "https://bad_host/v1",
        "https://host\\evil/v1",
    ] {
        assert_eq!(with_url(bad), Some("base_url"), "{bad:?}");
    }
}

#[test]
fn base_url_rejects_malformed_ipv6_literals_and_dns_host_names() {
    use v1::{AccountRefreshOwner as Owner, AccountSourceKind as Kind};
    let with_url = |url: &str| {
        let mut custom = source(Kind::Custom, Owner::None);
        custom.base_url = Some(url.into());
        account_field_error(&custom)
    };
    for bad in [
        "https://[:::]",
        "https://[:::]:443/v1",
        "https://[1::2::3]/v1",
        "https://[:1]/v1",
        "https://[1:]/v1",
        "https://[1:2]/v1",
        "https://[12345::1]/v1",
        "https://[1:2:3:4:5:6:7:8:9]/v1",
        "https://[deadbeef]/v1",
        "https://[::ffff:127.0.0.1]/v1",
    ] {
        assert_eq!(with_url(bad), Some("base_url"), "{bad:?}");
    }
    let long_label = format!("https://{}.test/v1", "a".repeat(64));
    let long_host = format!("https://{}/v1", vec!["a".repeat(63); 4].join("."));
    for bad in [
        "https://example..test/v1",
        "https://.example.test/v1",
        "https://./v1",
        "https://.:443/v1",
        "https://example.test../v1",
        "https://.example.test./v1",
        "https://example..test./v1",
        "https://-example.test/v1",
        "https://example-.test/v1",
        "https://a.-b.test/v1",
        "https://a.b-.test/v1",
        "https://..test/v1",
        long_label.as_str(),
        long_host.as_str(),
    ] {
        assert_eq!(with_url(bad), Some("base_url"), "{bad:?}");
    }
    let max_host = format!(
        "https://{}.{}.{}.{}/v1",
        "a".repeat(63),
        "a".repeat(63),
        "a".repeat(63),
        "a".repeat(61)
    );
    for good in [
        "https://[::1]/v1",
        "https://[::1]:8443/v1",
        "https://[2001:db8::1]:443/v1",
        "https://[2001:db8:0:0:0:0:0:1]/v1",
        "https://proxy.example.test",
        "https://example.test./v1",
        "https://proxy.test.:443/v1",
        "https://localhost./v1",
        "https://a-b.c-1.example.test:443/v1",
        "http://127.0.0.1:8000/v1",
        "https://h/p",
        max_host.as_str(),
    ] {
        assert_eq!(with_url(good), None, "{good:?}");
    }
}

#[test]
fn wire_byte_limits_count_utf8_bytes_not_characters() {
    use v1::{AccountRefreshOwner as Owner, AccountSourceKind as Kind};
    let custom = || {
        let mut s = source(Kind::Custom, Owner::None);
        s.base_url = Some("https://llm.example.test/v1".into());
        s
    };
    let local = || {
        let mut s = source(Kind::Local, Owner::LocalHarness);
        s.home_path = Some("/state/accounts/claude/acct-1".into());
        s
    };

    let mut identity = custom();
    identity.upstream_identity = "é".repeat(MAX_PROVIDER_ACCOUNT_ID_BYTES / 2);
    assert_eq!(account_field_error(&identity), None);
    identity.upstream_identity = "é".repeat(MAX_PROVIDER_ACCOUNT_ID_BYTES / 2 + 1);
    assert_eq!(account_field_error(&identity), Some("upstream_identity"));

    let mut home = local();
    home.home_path = Some(format!(
        "/{}",
        "é".repeat(MAX_ACCOUNT_HOME_PATH_BYTES / 2 - 1)
    ));
    assert_eq!(account_field_error(&home), None);
    home.home_path = Some(format!("/{}", "é".repeat(MAX_ACCOUNT_HOME_PATH_BYTES / 2)));
    assert_eq!(account_field_error(&home), Some("home_path"));

    let exact = format!(
        "https://h/{}",
        "é".repeat((MAX_ACCOUNT_BASE_URL_BYTES - 10) / 2)
    );
    assert_eq!(exact.len(), MAX_ACCOUNT_BASE_URL_BYTES);
    let mut url = custom();
    url.base_url = Some(exact);
    assert_eq!(account_field_error(&url), None);
    url.base_url = Some(format!(
        "https://h/{}p",
        "é".repeat((MAX_ACCOUNT_BASE_URL_BYTES - 10) / 2)
    ));
    assert_eq!(account_field_error(&url), Some("base_url"));
    url.base_url = Some(format!(
        "https://h/{}",
        "é".repeat((MAX_ACCOUNT_BASE_URL_BYTES - 10) / 2 + 1)
    ));
    assert_eq!(account_field_error(&url), Some("base_url"));

    let mut secret = custom();
    secret.secret_ref = Some(format!(
        "vault:{}",
        "é".repeat((MAX_SECRET_REF_BYTES - 6) / 2)
    ));
    assert_eq!(account_field_error(&secret), None);
    secret.secret_ref = Some(format!(
        "vault:{}",
        "é".repeat((MAX_SECRET_REF_BYTES - 6) / 2 + 1)
    ));
    assert_eq!(account_field_error(&secret), Some("secret_ref"));

    let waive = |reason: String| v1::WaiveDesignGateRequest { meta: None, reason };
    assert_eq!(
        validate_waive_design_gate(&waive("é".repeat(MAX_DESIGN_WAIVER_REASON_BYTES / 2))),
        Ok(())
    );
    assert_eq!(
        validate_waive_design_gate(&waive("é".repeat(MAX_DESIGN_WAIVER_REASON_BYTES / 2 + 1))),
        Err(ConversionError::AboveMaximum {
            field: "reason",
            value: MAX_DESIGN_WAIVER_REASON_BYTES as u64 + 2,
            max: MAX_DESIGN_WAIVER_REASON_BYTES as u64,
        })
    );

    let mut fits = red_before_green();
    fits.test_command = "é".repeat(MAX_TEST_COMMAND_BYTES / 2);
    assert_eq!(validate_red_before_green(&fits), Ok(()));
    fits.test_command = "é".repeat(MAX_TEST_COMMAND_BYTES / 2 + 1);
    assert_eq!(
        validate_red_before_green(&fits),
        Err(ConversionError::AboveMaximum {
            field: "test_command",
            value: MAX_TEST_COMMAND_BYTES as u64 + 2,
            max: MAX_TEST_COMMAND_BYTES as u64,
        })
    );

    let mut stat = attestation();
    stat.diffstat = "é".repeat(MAX_DIFFSTAT_BYTES / 2);
    assert_eq!(validate_lane_attestation(&stat), Ok(()));
    stat.diffstat = "é".repeat(MAX_DIFFSTAT_BYTES / 2 + 1);
    assert_eq!(
        validate_lane_attestation(&stat),
        Err(ConversionError::AboveMaximum {
            field: "diffstat",
            value: MAX_DIFFSTAT_BYTES as u64 + 2,
            max: MAX_DIFFSTAT_BYTES as u64,
        })
    );
}

#[test]
fn bind_tab_rejects_predecided_external_origin_approvals_while_stored_bindings_allow_all_four() {
    use v1::ExternalOriginApproval::{self, Approved, Denied, NotRequired, Pending};
    let binding = |approval: ExternalOriginApproval| v1::BrowserTabBinding {
        actor_id: "agent-1".into(),
        mission_id: "m-1".into(),
        profile_id: "default".into(),
        tab_id: "7".into(),
        frame_id: "0".into(),
        document_id: "doc".into(),
        origin: "https://example.test".into(),
        attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
        external_origin_approval: Some(approval as i32),
        ..Default::default()
    };
    let bind = |approval: ExternalOriginApproval| v1::BindTabRequest {
        meta: None,
        binding: Some(binding(approval)),
    };
    for approval in [NotRequired, Pending, Approved, Denied] {
        assert_eq!(
            validate_tab_binding(&binding(approval)),
            Ok(()),
            "stored binding accepts {approval:?}"
        );
    }
    for approval in [NotRequired, Pending] {
        assert_eq!(
            validate_bind_tab(&bind(approval)),
            Ok(()),
            "bind accepts {approval:?}"
        );
    }
    for approval in [Approved, Denied] {
        assert_eq!(
            validate_bind_tab(&bind(approval)),
            Err(ConversionError::Invalid {
                field: "binding.external_origin_approval",
                reason: "must not be pre-decided on bind (expected not_required or pending)",
            }),
            "bind rejects {approval:?}"
        );
    }
}

#[test]
fn browser_origins_are_bare_http_origins_without_credentials_or_paths() {
    for good in [
        "https://example.test",
        "http://localhost:3000",
        "https://[::1]:8443",
        "http://127.0.0.1:8080",
    ] {
        assert_eq!(
            validate_browser_origin("binding.origin", good),
            Ok(()),
            "{good:?} must be accepted"
        );
    }
    for bad in [
        "https://user:pass@example.com",
        "https://token@example.com",
        "https://example.com/path",
        "https://example.com?q=1",
        "https://example.com#frag",
        "http://example.com:0",
        "http://example.com:99999",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "",
        " https://example.com",
        "https://example.com ",
        "https://example.com\t",
        "https://example.com\\evil",
        "https://example.com:",
        "https://example.com/",
        "https://",
    ] {
        assert!(
            matches!(
                validate_browser_origin("binding.origin", bad),
                Err(ConversionError::Invalid {
                    field: "binding.origin",
                    ..
                })
            ),
            "{bad:?} must be rejected"
        );
    }
    for bad in [
        "https://user:pass@example.com",
        "https://token@example.com",
        "https://example.com/path",
        "https://example.com?q=1",
        "https://example.com#frag",
        "http://example.com:0",
        "http://example.com:99999",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "",
        " https://example.com",
    ] {
        let binding = v1::BrowserTabBinding {
            origin: bad.into(),
            attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
            external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
            ..Default::default()
        };
        assert!(
            matches!(
                validate_bind_tab(&v1::BindTabRequest {
                    meta: None,
                    binding: Some(binding),
                }),
                Err(ConversionError::Invalid {
                    field: "binding.origin",
                    ..
                })
            ),
            "bind_tab must reject {bad:?}"
        );
    }
}

#[test]
fn grants_tab_bindings_and_design_decisions_mirror_0012() {
    let grant = |kind: Option<i32>| v1::CreateThreadReadGrantRequest {
        meta: None,
        thread_id: "thread-1".into(),
        grantee_id: "agent-1".into(),
        grantee_kind: kind,
    };
    assert_eq!(
        validate_create_thread_read_grant(&grant(Some(v1::ThreadReadGranteeKind::Agent as i32))),
        Ok(())
    );
    assert_eq!(
        validate_create_thread_read_grant(&grant(None)),
        Err(ConversionError::Missing {
            field: "grantee_kind"
        })
    );
    assert_eq!(
        validate_create_thread_read_grant(&grant(Some(7))),
        Err(ConversionError::UnknownEnum {
            field: "grantee_kind",
            value: 7
        })
    );
    let mut threadless = grant(Some(0));
    threadless.thread_id.clear();
    assert_eq!(
        validate_create_thread_read_grant(&threadless),
        Err(ConversionError::Missing { field: "thread_id" })
    );

    let binding = |origin: &str, approval: v1::ExternalOriginApproval| v1::BrowserTabBinding {
        actor_id: "agent-1".into(),
        mission_id: "m-1".into(),
        profile_id: "default".into(),
        tab_id: "7".into(),
        frame_id: "0".into(),
        document_id: "doc".into(),
        origin: origin.into(),
        attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
        external_origin_approval: Some(approval as i32),
        ..Default::default()
    };
    let bind = |binding: Option<v1::BrowserTabBinding>| v1::BindTabRequest {
        meta: None,
        binding,
    };
    assert_eq!(
        validate_bind_tab(&bind(Some(binding(
            "https://example.test",
            v1::ExternalOriginApproval::NotRequired
        )))),
        Ok(())
    );
    assert_eq!(
        validate_bind_tab(&bind(None)),
        Err(ConversionError::Missing { field: "binding" })
    );
    let mut unattached = binding(
        "https://example.test",
        v1::ExternalOriginApproval::NotRequired,
    );
    unattached.attachment = None;
    assert_eq!(
        validate_bind_tab(&bind(Some(unattached))),
        Err(ConversionError::Missing {
            field: "binding.attachment"
        })
    );
    let mut unknown = binding(
        "https://example.test",
        v1::ExternalOriginApproval::NotRequired,
    );
    unknown.external_origin_approval = Some(9);
    assert_eq!(
        validate_bind_tab(&bind(Some(unknown))),
        Err(ConversionError::UnknownEnum {
            field: "binding.external_origin_approval",
            value: 9
        })
    );

    let approve = |revision: u64, digest: &str| v1::ApproveDesignRequest {
        meta: None,
        artifact_revision: revision,
        content_digest: digest.into(),
    };
    assert_eq!(validate_approve_design(&approve(1, DIGEST)), Ok(()));
    assert_eq!(
        validate_approve_design(&approve(0, DIGEST)),
        Err(ConversionError::BelowMinimum {
            field: "artifact_revision",
            value: 0,
            min: 1
        })
    );
    assert!(matches!(
        validate_approve_design(&approve(1, "nope")),
        Err(ConversionError::Invalid {
            field: "content_digest",
            ..
        })
    ));
    let revise = |revision: u64| v1::ReviseDesignRequest {
        meta: None,
        artifact_revision: revision,
        feedback: "tighten spacing".into(),
    };
    assert_eq!(validate_revise_design(&revise(2)), Ok(()));
    assert_eq!(
        validate_revise_design(&revise(0)),
        Err(ConversionError::BelowMinimum {
            field: "artifact_revision",
            value: 0,
            min: 1
        })
    );
}

#[test]
fn stage_import_selected_item_ids_respect_bounds() {
    let req = |ids: Vec<String>| v1::StageImportRequest {
        meta: None,
        manifest_ref: None,
        duplicate_policy: None,
        selected_item_ids: ids,
    };
    assert_eq!(validate_stage_import(&req(Vec::new())), Ok(()));
    assert_eq!(
        validate_stage_import(&req(vec!["item-1".into(), "item-2".into()])),
        Ok(())
    );
    assert_eq!(
        validate_stage_import(&req(vec!["".into()])),
        Err(ConversionError::Missing {
            field: "selected_item_ids"
        })
    );
    let over = (0..=MAX_STAGE_IMPORT_SELECTED_ITEMS)
        .map(|i| format!("item-{i}"))
        .collect();
    assert_eq!(
        validate_stage_import(&req(over)),
        Err(ConversionError::AboveMaximum {
            field: "selected_item_ids",
            value: (MAX_STAGE_IMPORT_SELECTED_ITEMS + 1) as u64,
            max: MAX_STAGE_IMPORT_SELECTED_ITEMS as u64,
        })
    );
}

fn action_prompt() -> v1::ActionPromptBody {
    v1::ActionPromptBody {
        dedup_key: "browser.origin:example".into(),
        category: "browser.origin".into(),
        severity: Some(v1::PromptSeverity::ActionRequired as i32),
        surface: Some(v1::PromptSurface::NeedsYou as i32),
        title: "Browser setup required".into(),
        body: "Open settings or dismiss.\n\tSecond line.".into(),
        details: vec![v1::PromptDetail {
            label: "Origin".into(),
            value: "https://example.test".into(),
            monospace: true,
        }],
        actions: vec![
            v1::PromptAction {
                action_id: "dismiss".into(),
                label: "Dismiss".into(),
                style: Some(v1::PromptActionStyle::Secondary as i32),
                behavior: Some(v1::prompt_action::Behavior::Resolve(true)),
                keeps_open: false,
            },
            v1::PromptAction {
                action_id: "open_settings".into(),
                label: "Open settings".into(),
                style: Some(v1::PromptActionStyle::Primary as i32),
                behavior: Some(v1::prompt_action::Behavior::NavigateRoute(
                    "settings:tools#browser".into(),
                )),
                keeps_open: true,
            },
            v1::PromptAction {
                action_id: "docs".into(),
                label: "Docs".into(),
                style: Some(v1::PromptActionStyle::Ghost as i32),
                behavior: Some(v1::prompt_action::Behavior::OpenDocUrl(
                    "https://akort.dev/docs/browser".into(),
                )),
                keeps_open: true,
            },
        ],
    }
}

#[test]
fn action_prompt_routes_and_doc_urls_are_strictly_bounded() {
    use akort_proto::{
        ALLOWED_ACTION_PROMPT_ROUTES, validate_action_prompt_doc_url, validate_action_prompt_route,
    };
    for route in ALLOWED_ACTION_PROMPT_ROUTES {
        assert_eq!(validate_action_prompt_route("route", route), Ok(()));
    }
    for bad in ["", "settings", "settings:tools#other", "https://akort.dev"] {
        assert!(matches!(
            validate_action_prompt_route("route", bad),
            Err(ConversionError::Invalid { field: "route", .. })
        ));
    }
    for good in [
        "https://akort.dev",
        "https://akort.dev/",
        "https://akort.dev/docs/guide?v=1#top",
        "https://AKORT.DEV/docs",
        "https://github.com/akort-org",
        "https://github.com/akort-org/akort/blob/main/README.md",
    ] {
        assert_eq!(
            validate_action_prompt_doc_url("url", good),
            Ok(()),
            "{good:?}"
        );
    }
    for bad in [
        "",
        "http://akort.dev/docs",
        "https://evil.com/docs",
        "https://akort.dev@evil.com/docs",
        "https://akort.dev:8443/docs",
        "https://github.com/other-org/repo",
        "https://github.com/akort-org-fake/repo",
        "https://github.com/akort-org/../other",
        "https://github.com/akort-org/./repo",
        "https://github.com/akort-org/%2e%2e/other",
        "https://github.com/akort-org/%2E%2E/other",
        "https://akort.dev/docs/a%2fb",
        "https://akort.dev/docs/a%5cb",
        "https://akort.dev\\evil",
        "https://akort.dev/docs with space",
    ] {
        assert!(
            validate_action_prompt_doc_url("url", bad).is_err(),
            "{bad:?} must be rejected"
        );
    }
    let long = format!(
        "https://akort.dev/{}",
        "a".repeat(akort_proto::MAX_ACTION_PROMPT_DOC_URL_BYTES)
    );
    assert!(matches!(
        validate_action_prompt_doc_url("url", &long),
        Err(ConversionError::AboveMaximum { field: "url", .. })
    ));
}

#[test]
fn action_prompt_body_and_answer_enforce_all_invariants() {
    use akort_proto::{
        MAX_ACTION_PROMPT_ACTIONS, MAX_ACTION_PROMPT_BODY_BYTES, MAX_ACTION_PROMPT_CATEGORY_BYTES,
        MAX_ACTION_PROMPT_DEDUP_KEY_BYTES, MAX_ACTION_PROMPT_DETAILS,
        MAX_ACTION_PROMPT_TITLE_BYTES, validate_action_prompt_answer, validate_action_prompt_body,
    };
    let ok = action_prompt();
    assert_eq!(validate_action_prompt_body(&ok), Ok(()));

    let resolve_answer = v1::RequestAnswer {
        answer: Some(v1::request_answer::Answer::OptionKey("dismiss".into())),
    };
    assert_eq!(validate_action_prompt_answer(&ok, &resolve_answer), Ok(()));

    for bad_answer in [
        v1::RequestAnswer { answer: None },
        v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey("unknown".into())),
        },
        v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey(
                "open_settings".into(),
            )),
        },
        v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey("docs".into())),
        },
        v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::Approval(
                v1::ApprovalDecision::AllowOnce as i32,
            )),
        },
        v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::CustomRef(v1::Ref::default())),
        },
    ] {
        assert!(
            validate_action_prompt_answer(&ok, &bad_answer).is_err(),
            "{bad_answer:?} must be rejected"
        );
    }

    let cases: &[fn(&mut v1::ActionPromptBody)] = &[
        |p| p.dedup_key = "has space".into(),
        |p| p.dedup_key = "k".repeat(MAX_ACTION_PROMPT_DEDUP_KEY_BYTES + 1),
        |p| p.category = "nodot".into(),
        |p| p.category = ".lead".into(),
        |p| p.category = "trail.".into(),
        |p| p.category = "a..b".into(),
        |p| p.category = "Upper.Case".into(),
        |p| p.category = format!("a.{}", "b".repeat(MAX_ACTION_PROMPT_CATEGORY_BYTES)),
        |p| p.severity = None,
        |p| p.severity = Some(99),
        |p| p.surface = None,
        |p| p.surface = Some(99),
        |p| p.title = "   ".into(),
        |p| p.title = "bad\ntitle".into(),
        |p| p.title = "t".repeat(MAX_ACTION_PROMPT_TITLE_BYTES + 1),
        |p| p.body = " \n\t ".into(),
        |p| p.body = "bad\rbody".into(),
        |p| p.body = "b".repeat(MAX_ACTION_PROMPT_BODY_BYTES + 1),
        |p| {
            p.details = vec![
                v1::PromptDetail {
                    label: "L".into(),
                    value: "V".into(),
                    monospace: false,
                };
                MAX_ACTION_PROMPT_DETAILS + 1
            ];
        },
        |p| p.details[0].label = "bad\nlabel".into(),
        |p| p.details[0].value = "bad\u{0}value".into(),
        |p| p.actions.clear(),
        |p| {
            p.actions = (0..=MAX_ACTION_PROMPT_ACTIONS)
                .map(|i| v1::PromptAction {
                    action_id: format!("a{i}"),
                    label: "A".into(),
                    style: Some(v1::PromptActionStyle::Secondary as i32),
                    behavior: Some(v1::prompt_action::Behavior::Resolve(true)),
                    keeps_open: false,
                })
                .collect();
        },
        |p| {
            p.actions[1].action_id = p.actions[0].action_id.clone();
        },
        |p| p.actions[0].action_id = "BAD".into(),
        |p| p.actions[0].style = None,
        |p| p.actions[0].behavior = None,
        |p| p.actions[0].keeps_open = true,
        |p| {
            p.actions[0].behavior = Some(v1::prompt_action::Behavior::Resolve(false));
        },
    ];
    for (idx, mutate) in cases.iter().enumerate() {
        let mut p = action_prompt();
        mutate(&mut p);
        assert!(
            validate_action_prompt_body(&p).is_err(),
            "case {idx} must be rejected"
        );
    }

    let mut bad_keeps_open = action_prompt();
    bad_keeps_open.actions[0].keeps_open = true;
    assert!(validate_action_prompt_answer(&bad_keeps_open, &resolve_answer).is_err());
}

fn pad_action_prompt_row(request: &mut v1::OwnerRequest, target: usize) {
    let need = target
        .checked_sub(akort_proto::action_prompt_request_budget_bytes(request))
        .expect("row starts below the target");
    let Some(v1::owner_request::Body::ActionPrompt(prompt)) = request.body.as_mut() else {
        panic!("not an action prompt");
    };
    let in_body = need.min(akort_proto::MAX_ACTION_PROMPT_BODY_BYTES - prompt.body.len());
    prompt.body.push_str(&"b".repeat(in_body));
    let Some(v1::prompt_action::Behavior::OpenDocUrl(url)) = prompt.actions[2].behavior.as_mut()
    else {
        panic!("third action opens a doc url");
    };
    url.push_str(&"u".repeat(need - in_body));
    akort_proto::validate_action_prompt_body(prompt).expect("fits per-field limits");
    assert_eq!(
        akort_proto::action_prompt_request_budget_bytes(request),
        target
    );
}

#[test]
fn open_action_prompt_rows_reserve_room_for_their_resolution() {
    use akort_proto::{
        ACTION_PROMPT_REVISION_RESERVE_BYTES, MAX_ACTION_PROMPT_REQUEST_ROW_BYTES,
        MAX_ACTION_PROMPT_RESOLUTION_BYTES, MAX_ACTION_PROMPT_UNRESOLVED_ROW_BYTES,
        action_prompt_request_budget_bytes, estimate_action_prompt_request_row_bytes,
        validate_action_prompt_answer, validate_action_prompt_owner_request_budget,
    };
    let mut prompt = action_prompt();
    prompt.actions[0].action_id = "k".repeat(64);
    prompt.details = (0..akort_proto::MAX_ACTION_PROMPT_DETAILS)
        .map(|i| v1::PromptDetail {
            label: format!("l{i}"),
            value: "v".repeat(akort_proto::MAX_ACTION_PROMPT_DETAIL_VALUE_BYTES),
            monospace: false,
        })
        .collect();
    let base = v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            kind: "requests".into(),
            id: "action-prompt-000001".into(),
            revision: 1,
            environment_id: "env-local".into(),
        }),
        source_id: "agent-1".into(),
        blocking: true,
        body: Some(v1::owner_request::Body::ActionPrompt(prompt.clone())),
        ..Default::default()
    };
    let resolution = v1::RequestResolution {
        actor_id: "a".repeat(512),
        device_id: "d".repeat(1_024),
        resolved_at: Some(prost_types::Timestamp {
            seconds: 1_800_000_000,
            nanos: 999_999_999,
        }),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey("k".repeat(64))),
        }),
    };

    let mut open = base.clone();
    pad_action_prompt_row(&mut open, MAX_ACTION_PROMPT_UNRESOLVED_ROW_BYTES);
    assert_eq!(validate_action_prompt_owner_request_budget(&open), Ok(()));

    let mut answered = open.clone();
    let answer = resolution.answer.as_ref().expect("answer");
    assert_eq!(validate_action_prompt_answer(&prompt, answer), Ok(()));
    answered.resolution = Some(resolution.clone());
    answered.r#ref.as_mut().expect("ref").revision = u64::MAX;
    let mut without_resolution = answered.clone();
    without_resolution.resolution = None;
    let resolution_wire_len = prost::encoding::message::encoded_len(12, &resolution);
    assert_eq!(
        answered.encoded_len().saturating_sub(resolution_wire_len),
        without_resolution.encoded_len()
    );
    assert_eq!(
        estimate_action_prompt_request_row_bytes(&answered),
        estimate_action_prompt_request_row_bytes(&open)
    );
    assert_eq!(
        action_prompt_request_budget_bytes(&answered),
        action_prompt_request_budget_bytes(&without_resolution)
    );
    assert!(
        without_resolution.encoded_len() - open.encoded_len()
            <= ACTION_PROMPT_REVISION_RESERVE_BYTES
    );
    assert!(answered.encoded_len() > MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);
    assert_eq!(
        validate_action_prompt_owner_request_budget(&answered),
        Ok(())
    );

    for size in [
        MAX_ACTION_PROMPT_UNRESOLVED_ROW_BYTES + 1,
        MAX_ACTION_PROMPT_REQUEST_ROW_BYTES,
    ] {
        let mut over = base.clone();
        pad_action_prompt_row(&mut over, size);
        assert_eq!(
            validate_action_prompt_owner_request_budget(&over),
            Err(ConversionError::AboveMaximum {
                field: "owner_request.row_bytes",
                value: size as u64,
                max: MAX_ACTION_PROMPT_UNRESOLVED_ROW_BYTES as u64,
            })
        );
    }

    let mut full = base.clone();
    full.resolution = Some(resolution);
    let mut over = full.clone();
    pad_action_prompt_row(&mut full, MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);
    assert!(full.encoded_len() > MAX_ACTION_PROMPT_REQUEST_ROW_BYTES);
    assert_eq!(validate_action_prompt_owner_request_budget(&full), Ok(()));
    pad_action_prompt_row(&mut over, MAX_ACTION_PROMPT_REQUEST_ROW_BYTES + 1);
    assert!(validate_action_prompt_owner_request_budget(&over).is_err());

    let mut oversized_resolution = base;
    let huge_resolution = v1::RequestResolution {
        actor_id: "a".repeat(512),
        device_id: "d".repeat(MAX_ACTION_PROMPT_RESOLUTION_BYTES),
        resolved_at: Some(prost_types::Timestamp {
            seconds: 1_800_000_000,
            nanos: 0,
        }),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey("k".repeat(64))),
        }),
    };
    let huge_len = prost::encoding::message::encoded_len(12, &huge_resolution);
    assert!(huge_len > MAX_ACTION_PROMPT_RESOLUTION_BYTES);
    oversized_resolution.resolution = Some(huge_resolution);
    assert_eq!(
        validate_action_prompt_owner_request_budget(&oversized_resolution),
        Err(ConversionError::AboveMaximum {
            field: "owner_request.resolution_bytes",
            value: huge_len as u64,
            max: MAX_ACTION_PROMPT_RESOLUTION_BYTES as u64,
        })
    );
}
