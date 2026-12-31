use super::*;

#[test]
fn wave4_transcript_attachment_strict_caps_and_rejection_isolation() {
    use akort_client::v1::event::Change;
    use akort_client::{
        MAX_ATTACHMENT_METADATA_BYTES, MAX_ATTACHMENT_ROW_BYTES, MAX_ATTACHMENTS_PER_ITEM,
        MAX_TRANSCRIPT_ATTACHMENTS_BYTES, StoreSnapshot, decode_attachment_proto,
        decode_transcript_attachments, estimate_attachment_bytes, validate_transcript_attachments,
    };

    assert_eq!(MAX_ATTACHMENTS_PER_ITEM, 16);
    assert_eq!(MAX_ATTACHMENT_METADATA_BYTES, 1_024);
    assert_eq!(MAX_ATTACHMENT_ROW_BYTES, 1_536);
    assert_eq!(MAX_TRANSCRIPT_ATTACHMENTS_BYTES, 16_384);

    let max_attachments: Vec<v1::Attachment> = (0..MAX_ATTACHMENTS_PER_ITEM)
        .map(|i| attachment(&format!("att-{i}")))
        .collect();
    assert!(validate_transcript_attachments(&max_attachments).is_ok());
    let valid_item = transcript_item("ti-max", 1, max_attachments.clone());
    assert_eq!(
        decode_transcript_attachments(&valid_item).unwrap().len(),
        MAX_ATTACHMENTS_PER_ITEM
    );

    let max_spec = max_shape_attachment();
    assert_eq!(max_spec.encoded_len(), MAX_ATTACHMENT_METADATA_BYTES);
    assert!(estimate_attachment_bytes(&max_spec) <= MAX_ATTACHMENT_ROW_BYTES);
    assert!(validate_transcript_attachments(std::slice::from_ref(&max_spec)).is_ok());
    let encoded = max_spec.encode_to_vec();
    assert_eq!(decode_attachment_proto(&encoded).unwrap(), max_spec);
    assert!(matches!(
        decode_attachment_proto(&vec![0u8; MAX_ATTACHMENT_METADATA_BYTES + 1]),
        Err(akort_client::ClientError::InvalidArgument(message)) if message.contains("1025")
    ));
    assert!(matches!(
        decode_attachment_proto(&[0xff]),
        Err(akort_client::ClientError::InvalidArgument(message)) if message.contains("invalid attachment metadata")
    ));

    let mut view = StoreSnapshot::default();
    view.try_apply_change(Change::TranscriptItem(valid_item.clone()))
        .unwrap();
    assert_eq!(view.thread_transcript("th-1").len(), 1);

    let mut rejected = 0u64;
    let mut check_rejected = |view: &mut StoreSnapshot, item: v1::TranscriptItem| {
        let before = view.transcript.clone();
        assert!(matches!(
            view.try_apply_change(Change::TranscriptItem(item)),
            Err(akort_client::ClientError::InvalidArgument(_))
        ));
        assert!(Arc::ptr_eq(&before, &view.transcript));
        rejected += 1;
        assert_eq!(view.rejected_malformed_events, rejected);
        assert!(view.stale.contains("transcript"));
    };

    let mut too_many = max_attachments.clone();
    too_many.push(attachment("att-extra"));
    check_rejected(&mut view, transcript_item("ti-1", 1, too_many));

    let mut oversized_metadata = attachment("big-meta");
    oversized_metadata.name = "n".repeat(MAX_ATTACHMENT_METADATA_BYTES + 40);
    assert!(oversized_metadata.encoded_len() > MAX_ATTACHMENT_METADATA_BYTES);
    check_rejected(
        &mut view,
        transcript_item("ti-2", 1, vec![oversized_metadata]),
    );

    let mut oversized_row = attachment("big-row");
    oversized_row.name = "n".repeat(1_400);
    assert!(estimate_attachment_bytes(&oversized_row) > MAX_ATTACHMENT_ROW_BYTES);
    check_rejected(&mut view, transcript_item("ti-3", 1, vec![oversized_row]));

    let mut bad_sha = attachment("bad-sha");
    bad_sha.sha256 = "not-hex".into();
    check_rejected(&mut view, transcript_item("ti-4", 1, vec![bad_sha]));

    check_rejected(
        &mut view,
        transcript_item("ti-5", 1, vec![attachment("dup"), attachment("dup")]),
    );

    let stale_after_first = view.stale.clone();
    check_rejected(
        &mut view,
        transcript_item("ti-6", 1, vec![attachment("dup2"), attachment("dup2")]),
    );
    assert!(Arc::ptr_eq(&stale_after_first, &view.stale));
    assert_eq!(view.thread_transcript("th-1").len(), 1);
    view.try_apply_change(Change::TranscriptItem(transcript_item(
        "ti-ok",
        1,
        vec![max_spec],
    )))
    .unwrap();
    assert_eq!(view.thread_transcript("th-1").len(), 2);
}

#[test]
fn wave4_update_status_import_pipeline_and_pr_guides() {
    use akort_client::v1::event::Change;
    use akort_client::{ClientError, StoreSnapshot};

    let mut updates = StoreSnapshot::default();
    assert!(updates.update_status().is_none());
    assert!(updates.update_phase().is_none());
    assert!(!updates.has_available_update());
    assert!(!updates.has_staged_update());
    let mut status = update_status();
    updates.apply_update_status(status.clone()).unwrap();
    let before = arc_fingerprint(&updates);
    updates.apply_update_status(status.clone()).unwrap();
    assert_untouched(&before, &arc_fingerprint(&updates), &[]);
    assert_eq!(updates.update_status(), Some(&status));
    assert_eq!(updates.update_phase(), Some(v1::UpdatePhase::Available));
    assert!(updates.has_available_update());
    assert!(!updates.has_staged_update());

    status.phase = Some(v1::UpdatePhase::Staged as i32);
    status.available.as_mut().unwrap().version.clear();
    status.staged = Some(v1::UpdateCandidate {
        version: "1.2.0".into(),
        ..Default::default()
    });
    updates.apply_update_status(status.clone()).unwrap();
    assert_ne!(
        before
            .0
            .iter()
            .find(|(n, _, _)| *n == "update_status")
            .map(|(_, p, _)| *p),
        arc_fingerprint(&updates)
            .0
            .iter()
            .find(|(n, _, _)| *n == "update_status")
            .map(|(_, p, _)| *p)
    );
    assert_eq!(updates.update_phase(), Some(v1::UpdatePhase::Staged));
    assert!(!updates.has_available_update());
    assert!(updates.has_staged_update());
    updates.apply_change(deleted("update_status", ""));
    assert!(updates.update_status().is_none());
    assert!(updates.update_phase().is_none());
    assert!(!updates.has_staged_update());

    let mut imports = StoreSnapshot::default();
    imports
        .apply_import_manifest(import_manifest("im-1"))
        .unwrap();
    imports
        .apply_import_manifest(import_manifest("im-2"))
        .unwrap();
    imports
        .apply_import_item(import_item("ii-1", "im-1"))
        .unwrap();
    imports
        .apply_import_item(import_item("ii-2", "im-1"))
        .unwrap();
    imports
        .apply_import_item(import_item("ii-3", "im-2"))
        .unwrap();
    assert_eq!(imports.import_items_for_manifest("im-1").len(), 2);
    assert_eq!(imports.import_items_for_manifest("im-2").len(), 1);
    assert!(matches!(
        imports.replace_import_items_for_manifest("", vec![]),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(matches!(
        imports.replace_import_items_for_manifest("im-1", vec![import_item("ii-x", "im-2")]),
        Err(ClientError::InvalidArgument(_))
    ));
    let before = arc_fingerprint(&imports);
    imports
        .replace_import_items_for_manifest("im-1", vec![import_item("ii-2", "im-1")])
        .unwrap();
    assert_untouched(&before, &arc_fingerprint(&imports), &["import_items"]);
    assert_eq!(imports.import_items_for_manifest("im-1").len(), 1);
    assert_eq!(imports.import_items_for_manifest("im-2").len(), 1);
    imports.apply_change(deleted("import_manifest", "im-1"));
    assert!(!imports.import_manifests.contains_key("im-1"));
    assert!(
        imports.import_items_for_manifest("im-1").is_empty(),
        "manifest delete cascades to its own indexed child items"
    );
    assert!(!imports.import_items.contains_key("ii-2"));
    assert_eq!(imports.import_items_for_manifest("im-2").len(), 1);
    assert!(imports.import_items.contains_key("ii-3"));
    assert_eq!(imports.import_items.len(), 1);

    let mut guides = StoreSnapshot::default();
    assert!(guides.pr_guide("pr-1").is_empty());
    for (id, pr_id, ordinal) in [
        ("g-3", "pr-1", 3),
        ("g-1", "pr-1", 1),
        ("g-2", "pr-1", 2),
        ("g-other", "pr-2", 0),
    ] {
        guides
            .apply_pr_guide_entry(guide_entry(id, pr_id, ordinal))
            .unwrap();
    }
    let ordered: Vec<&str> = guides
        .pr_guide("pr-1")
        .iter()
        .map(|g| g.r#ref.as_ref().unwrap().id.as_str())
        .collect();
    assert_eq!(ordered, ["g-1", "g-2", "g-3"]);

    let witness = max_witness();
    let mut full = v1::GuideEntry {
        r#ref: r("guide_entry", "g-full", 1),
        pr_id: "pr-full".into(),
        ordinal: 1,
        title: "t".repeat(512),
        summary: "s".repeat(2_048),
        red_before_green: Some(witness),
        ..Default::default()
    };
    assert!(
        akort_client::estimate_pr_guide_entry_row_bytes(&full)
            <= akort_client::MAX_PR_GUIDE_ENTRY_ROW_BYTES
    );
    guides.apply_pr_guide_entry(full.clone()).unwrap();
    assert_eq!(guides.pr_guide("pr-full").len(), 1);

    let mut bad_witness = full.clone();
    bad_witness.r#ref = r("guide_entry", "g-bad", 1);
    bad_witness.pr_id = "pr-bad".into();
    bad_witness.red_before_green.as_mut().unwrap().red_exit_code = 0;
    let before = arc_fingerprint(&guides);
    assert!(matches!(
        guides.apply_pr_guide_entry(bad_witness),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&guides), &[]);

    guides
        .try_apply_change(Change::Invalidated(v1::Ref {
            kind: "guides".into(),
            ..Default::default()
        }))
        .unwrap();
    assert!(guides.stale.contains("guides"));
    assert!(guides.is_pr_guide_stale("pr-1"));
    assert!(guides.is_pr_guide_stale("pr-2"));
    assert!(matches!(
        guides.replace_pr_guide("pr-1", vec![guide_entry("g-wrong", "pr-2", 1)]),
        Err(ClientError::InvalidArgument(_))
    ));
    assert!(guides.stale.contains("guides"));
    guides
        .replace_pr_guide("pr-1", vec![guide_entry("g-1", "pr-1", 1)])
        .unwrap();
    assert!(
        guides.stale.contains("guides"),
        "refreshing one PR never clears global guides staleness"
    );
    assert_eq!(guides.pr_guide("pr-1").len(), 1);
    assert_eq!(guides.pr_guide("pr-2").len(), 1);
    assert_eq!(guides.pr_guide("pr-full").len(), 1);
    full.title = "t".repeat(90 * 1_024);
    full.r#ref = r("guide_entry", "g-over", 1);
    full.pr_id = "pr-over".into();
    assert!(
        akort_client::estimate_pr_guide_entry_row_bytes(&full)
            > akort_client::MAX_PR_GUIDE_ENTRY_ROW_BYTES
    );
    assert!(matches!(
        guides.apply_pr_guide_entry(full),
        Err(ClientError::InvalidArgument(_))
    ));
    let before = arc_fingerprint(&guides);
    guides
        .apply_pr_guide_entry(guide_entry("g-1", "pr-1", 1))
        .ok();
    assert_untouched(&before, &arc_fingerprint(&guides), &[]);
}

#[test]
fn wave4_delta_isolation_and_noop_mutations_preserve_arcs() {
    use akort_client::v1::event::Change;
    use akort_client::{ClientError, StoreSnapshot};

    let mut view = StoreSnapshot::default();
    view.apply_change(Change::Agent(v1::Agent {
        r#ref: r("agent", "a1", 2),
        ..Default::default()
    }));
    view.apply_change(Change::PlanNode(v1::PlanNode {
        id: "n1".into(),
        revision: 1,
        ..Default::default()
    }));
    view.apply_change(Change::Mission(v1::Mission {
        r#ref: r("mission", "m1", 1),
        ..Default::default()
    }));

    let before = arc_fingerprint(&view);
    view.apply_change(deleted("agent", "missing"));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    view.apply_change(deleted("plan_node", "missing"));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    view.apply_change(deleted("pull_request", "missing"));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);

    view.try_apply_change(Change::Invalidated(v1::Ref {
        kind: "agents".into(),
        ..Default::default()
    }))
    .unwrap();
    let after_invalidated = arc_fingerprint(&view);
    assert!(
        after_invalidated
            .ptrs()
            .iter()
            .find(|(n, _)| *n == "stale")
            .unwrap()
            .1
            != before.ptrs().iter().find(|(n, _)| *n == "stale").unwrap().1
    );
    view.try_apply_change(Change::Invalidated(v1::Ref {
        kind: "agents".into(),
        ..Default::default()
    }))
    .unwrap();
    assert_untouched(&after_invalidated, &arc_fingerprint(&view), &[]);

    let before = arc_fingerprint(&view);
    view.apply_change(Change::Agent(v1::Agent {
        r#ref: r("agent", "a1", 1),
        title: "stale".into(),
        ..Default::default()
    }));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);
    assert_eq!(view.agents["a1"].r#ref.as_ref().unwrap().revision, 2);

    let before = arc_fingerprint(&view);
    view.apply_change(Change::PlanNode(v1::PlanNode {
        id: "n2".into(),
        revision: 1,
        ..Default::default()
    }));
    assert_untouched(&before, &arc_fingerprint(&view), &["plan_nodes"]);

    let before = arc_fingerprint(&view);
    view.apply_change(Change::PlanNode(v1::PlanNode {
        id: "n1".into(),
        revision: 0,
        ..Default::default()
    }));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);

    let before = arc_fingerprint(&view);
    view.try_apply_change(Change::Invalidated(v1::Ref {
        kind: "lane_gates".into(),
        ..Default::default()
    }))
    .unwrap();
    assert!(
        view.lane_gates.is_empty(),
        "empty lane_gates is not cloned on invalidation"
    );
    assert_eq!(
        before
            .ptrs()
            .iter()
            .find(|(n, _)| *n == "lane_gates")
            .unwrap()
            .1,
        arc_fingerprint(&view)
            .ptrs()
            .iter()
            .find(|(n, _)| *n == "lane_gates")
            .unwrap()
            .1
    );

    let mut oversized = account_source("big", "claude", 1, 0);
    oversized.label = "x".repeat(akort_client::MAX_ACCOUNT_SOURCE_ROW_BYTES);
    let before = arc_fingerprint(&view);
    assert!(matches!(
        view.apply_account_source(oversized),
        Err(ClientError::InvalidArgument(_))
    ));
    assert_untouched(&before, &arc_fingerprint(&view), &[]);

    for n in [200usize, 5_000] {
        let mut populated = StoreSnapshot::default();
        let mut missions = BTreeMap::new();
        let mut agents = BTreeMap::new();
        let mut accounts = BTreeMap::new();
        let mut quotas = BTreeMap::new();
        let mut requests = BTreeMap::new();
        for i in 0..n {
            let id = format!("id-{i:05}");
            missions.insert(
                id.clone(),
                v1::Mission {
                    r#ref: r("mission", &id, 1),
                    ..Default::default()
                },
            );
            agents.insert(
                id.clone(),
                v1::Agent {
                    r#ref: r("agent", &id, 1),
                    ..Default::default()
                },
            );
            accounts.insert(
                id.clone(),
                v1::Account {
                    r#ref: r("account", &id, 1),
                    ..Default::default()
                },
            );
            quotas.insert(
                id.clone(),
                v1::QuotaWindow {
                    r#ref: r("quota", &id, 1),
                    ..Default::default()
                },
            );
            requests.insert(
                id.clone(),
                v1::OwnerRequest {
                    r#ref: r("owner_request", &id, 1),
                    ..Default::default()
                },
            );
        }
        populated.missions = Arc::new(missions);
        populated.agents = Arc::new(agents);
        populated.accounts = Arc::new(accounts);
        populated.quotas = Arc::new(quotas);
        populated.requests = Arc::new(requests);
        let before = arc_fingerprint(&populated);
        populated.apply_change(Change::OwnerRequest(v1::OwnerRequest {
            r#ref: r("owner_request", "new-request", 1),
            ..Default::default()
        }));
        assert_untouched(&before, &arc_fingerprint(&populated), &["requests"]);
        assert_eq!(populated.requests.len(), n + 1);
        assert!(populated.requests.contains_key("new-request"));
        let before = arc_fingerprint(&populated);
        populated.apply_change(Change::Agent(v1::Agent {
            r#ref: r("agent", "new-agent", 1),
            ..Default::default()
        }));
        assert_untouched(&before, &arc_fingerprint(&populated), &["agents"]);
        assert_eq!(populated.agents.len(), n + 1);
        let before = arc_fingerprint(&populated);
        populated.apply_change(Change::Mission(v1::Mission {
            r#ref: r("mission", "id-00000", 2),
            title: "updated".into(),
            ..Default::default()
        }));
        assert_untouched(&before, &arc_fingerprint(&populated), &["missions"]);
        assert_eq!(populated.missions.len(), n);
    }
}
