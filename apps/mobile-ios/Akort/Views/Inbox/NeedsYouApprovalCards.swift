import SwiftUI

internal struct ScarceModelApprovalCard: View {
    let item: NeedsYouItem
    let detail: ModelApprovalDetailRecord
    let isPrimaryCtaHost: Bool
    let isOffline: Bool
    let copiedNotice: Bool
    let onCopyUnsent: () -> Void
    let onApprove: (ModelApprovalBindingRecord) -> Void
    let onDeny: () -> Void
    let onManagePolicy: (String, String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 6) {
                Text("\(item.project) · \(item.mission)")
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.accent)
                Spacer()
                Text(InboxFormat.localizedKind(item.kind))
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.stateNeedsYou)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            }

            HStack {
                Text(item.title)
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Text("\(item.machine) · \(item.ageLabel)")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.tertiary)
            }

            Text(item.evidenceSummary)
                .font(AkortTypography.body)
                .foregroundStyle(AkortColor.body)

            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text(String(localized: "inbox.model.selected_label", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    Spacer()
                    Text("\(detail.binding.selectedModel) (\(detail.binding.reasoningEffort))")
                        .font(AkortTypography.mono)
                        .foregroundStyle(AkortColor.ink)
                }

                HStack {
                    Text(String(localized: "inbox.model.primary_label", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    Spacer()
                    Text("\(detail.roleKey) · \(detail.primaryModel)")
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.body)
                }

                HStack {
                    Text(String(localized: "inbox.model.binding_label", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    Spacer()
                    Text(
                        InboxFormat.render(
                            String(localized: "inbox.model.binding_summary", table: "Inbox"),
                            [
                                "account": detail.binding.accountId,
                                "gen": "\(detail.binding.accountGeneration)",
                                "rev": "\(detail.binding.policyRevision)"
                            ]
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.tertiary)
                }

                Text(detail.binding.routeSpec)
                    .font(AkortTypography.mono)
                    .foregroundStyle(AkortColor.tertiary)
            }
            .padding(10)
            .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))

            if let outcome = item.desktopOutcome {
                VStack(alignment: .leading, spacing: 8) {
                    Text(outcome)
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.stateDone)
                    Button(copiedNotice ? "inbox.copied" : "inbox.copy_unsent", action: onCopyUnsent)
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        .accessibilityIdentifier("inbox.copy_unsent.\(item.requestId)")
                }
            } else {
                if isOffline {
                    Text(String(localized: "inbox.offline_action_disabled", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.reconnect)
                }

                HStack(spacing: 8) {
                    Button {
                        onApprove(detail.binding)
                    } label: {
                        Text(String(localized: "inbox.model.approve", table: "Inbox"))
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(isPrimaryCtaHost ? AkortColor.onPrimary : AkortColor.ink)
                            .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                            .background(
                                isPrimaryCtaHost ? AkortColor.primary : AkortColor.tray,
                                in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                            )
                    }
                    .disabled(isOffline)
                    .accessibilityIdentifier("inbox.model.approve.\(item.requestId)")

                    Button {
                        onDeny()
                    } label: {
                        Text(String(localized: "inbox.model.deny", table: "Inbox"))
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.danger)
                            .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    }
                    .disabled(isOffline)
                    .accessibilityIdentifier("inbox.model.deny.\(item.requestId)")
                }

                Button {
                    onManagePolicy(detail.roleKey, detail.binding.selectedModel)
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: "slider.horizontal.3")
                        Text(String(localized: "inbox.model.manage_policy", table: "Inbox"))
                    }
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.accent)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.bg, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                }
                .accessibilityIdentifier("inbox.model.policy.\(item.requestId)")
            }
        }
        .padding(14)
        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                .stroke(AkortColor.cardEdge, lineWidth: 1)
        )
        .accessibilityIdentifier("inbox.card.\(item.requestId)")
    }
}

internal struct BrowserOriginApprovalCard: View {
    let item: NeedsYouItem
    let detail: BrowserOriginDetailRecord
    let isPrimaryCtaHost: Bool
    let isOffline: Bool
    let copiedNotice: Bool
    let onCopyUnsent: () -> Void
    let onDecision: (ApprovalDecision) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 6) {
                Text("\(item.project) · \(item.mission)")
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.accent)
                Spacer()
                Text(InboxFormat.localizedKind(item.kind))
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.stateWaiting)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(AkortColor.tint, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            }

            HStack {
                Text(item.title)
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Text("\(item.machine) · \(item.ageLabel)")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.tertiary)
            }

            Text(item.evidenceSummary)
                .font(AkortTypography.body)
                .foregroundStyle(AkortColor.body)

            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text(String(localized: "inbox.browser.origin_label", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    Spacer()
                    Text(detail.targetOrigin)
                        .font(AkortTypography.mono)
                        .foregroundStyle(AkortColor.ink)
                }

                HStack {
                    Text(String(localized: "inbox.browser.tool_label", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    Spacer()
                    Text(detail.tool)
                        .font(AkortTypography.mono)
                        .foregroundStyle(AkortColor.body)
                }

                if let binding = detail.binding {
                    HStack {
                        Text(String(localized: "inbox.browser.attachment_label", table: "Inbox"))
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                        Spacer()
                        Text("\(InboxFormat.localizedAttachment(binding.attachment)) · \(binding.tabId)")
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.tertiary)
                    }
                }

                if !detail.summary.isEmpty {
                    Text(detail.summary)
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                }
            }
            .padding(10)
            .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))

            if let outcome = item.desktopOutcome {
                VStack(alignment: .leading, spacing: 8) {
                    Text(outcome)
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.stateDone)
                    Button(copiedNotice ? "inbox.copied" : "inbox.copy_unsent", action: onCopyUnsent)
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        .accessibilityIdentifier("inbox.copy_unsent.\(item.requestId)")
                }
            } else {
                if isOffline {
                    Text(String(localized: "inbox.offline_action_disabled", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.reconnect)
                }

                VStack(spacing: 8) {
                    HStack(spacing: 8) {
                        Button {
                            onDecision(.allowOnce)
                        } label: {
                            Text(String(localized: "inbox.browser.allow_once", table: "Inbox"))
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(isPrimaryCtaHost ? AkortColor.onPrimary : AkortColor.ink)
                                .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                                .background(
                                    isPrimaryCtaHost ? AkortColor.primary : AkortColor.tray,
                                    in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                                )
                        }
                        .disabled(isOffline)
                        .accessibilityIdentifier("inbox.browser.allow_once.\(item.requestId)")

                        Button {
                            onDecision(.allowScope)
                        } label: {
                            Text(String(localized: "inbox.browser.allow_scope", table: "Inbox"))
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                                .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                                .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        }
                        .disabled(isOffline)
                        .accessibilityIdentifier("inbox.browser.allow_scope.\(item.requestId)")
                    }

                    Button {
                        onDecision(.deny)
                    } label: {
                        Text(String(localized: "inbox.browser.deny", table: "Inbox"))
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.danger)
                            .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.bg, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    }
                    .disabled(isOffline)
                    .accessibilityIdentifier("inbox.browser.deny.\(item.requestId)")
                }
            }
        }
        .padding(14)
        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                .stroke(AkortColor.cardEdge, lineWidth: 1)
        )
        .accessibilityIdentifier("inbox.card.\(item.requestId)")
    }
}

internal struct ModelApprovalPolicyEditorSheet: View {
    @Bindable var store: AkortMobileStore
    let initialPolicy: ModelApprovalPolicyRecord
    let onClose: () -> Void

    @State private var requireOwnerApproval: Bool

    init(store: AkortMobileStore, initialPolicy: ModelApprovalPolicyRecord, onClose: @escaping () -> Void) {
        self.store = store
        self.initialPolicy = initialPolicy
        self.onClose = onClose
        _requireOwnerApproval = State(initialValue: initialPolicy.requireOwnerApproval)
    }

    private var minQuota: ComposerDraft {
        store.composerDraft(DraftKeys.modelQuota(roleKey: initialPolicy.roleKey, modelKey: initialPolicy.modelKey))
    }

    private static func quota(from text: String) -> UInt32? {
        guard let value = UInt32(text), value <= 100 else { return nil }
        return value
    }

    var body: some View {
        let minQuota = minQuota
        let isQuotaValid = minQuota.isBlank || Self.quota(from: minQuota.trimmedText) != nil

        VStack(alignment: .leading, spacing: 14) {
            Text(String(localized: "inbox.model_policy.sheet_title", table: "Inbox"))
                .font(AkortTypography.navTitle)
                .foregroundStyle(AkortColor.ink)

            Text("\(initialPolicy.roleKey) · \(initialPolicy.modelKey)")
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.accent)

            Toggle(isOn: $requireOwnerApproval) {
                Text(String(localized: "inbox.model_policy.require_approval", table: "Inbox"))
                    .font(AkortTypography.body)
                    .foregroundStyle(AkortColor.ink)
            }
            .tint(AkortColor.primary)
            .accessibilityIdentifier("inbox.model_policy.require_toggle")

            VStack(alignment: .leading, spacing: 6) {
                Text(String(localized: "inbox.model_policy.min_quota_label", table: "Inbox"))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                TextField(
                    String(localized: "inbox.model_policy.min_quota_placeholder", table: "Inbox"),
                    text: store.draftBinding(minQuota.token)
                )
                .font(AkortTypography.editable)
                .foregroundStyle(AkortColor.ink)
                .padding(.horizontal, 12)
                .frame(minHeight: AkortMetrics.minHitTarget)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(isQuotaValid ? AkortColor.inputEdge : AkortColor.danger, lineWidth: 1)
                )
                .accessibilityIdentifier("inbox.model_policy.min_quota_input")
            }

            HStack(spacing: 10) {
                Button("common.cancel") {
                    store.discardDrafts([minQuota.token])
                    onClose()
                }
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))

                Button("common.save") {
                    let policy = initialPolicy
                    let isApprovalRequired = requireOwnerApproval
                    store.submitDrafts([minQuota.token]) { texts in
                        await store.saveModelApprovalPolicy(
                            ModelApprovalPolicyRecord(
                                roleKey: policy.roleKey,
                                modelKey: policy.modelKey,
                                requireOwnerApproval: isApprovalRequired,
                                minRemainingQuotaPct: Self.quota(from: texts[0]),
                                policyRevision: policy.policyRevision
                            )
                        )
                    }
                    onClose()
                }
                .font(AkortTypography.sectionTitle)
                .foregroundStyle(AkortColor.onPrimary)
                .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                .disabled(!isQuotaValid)
                .accessibilityIdentifier("inbox.model_policy.save")
            }

            Spacer()
        }
        .padding(AkortMetrics.sideGutter)
        .background(AkortColor.palette)
        .presentationDetents([.medium])
        .onAppear {
            if let quota = initialPolicy.minRemainingQuotaPct {
                store.prefillDraft(minQuota, with: String(quota))
            }
        }
    }
}

internal struct DesignGatesSection: View {
    @Bindable var store: AkortMobileStore
    @State private var reviseTarget: DesignGateRecord?
    @State private var waiveTarget: DesignGateRecord?

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text(String(localized: "inbox.design_gates.title", table: "Inbox"))
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Text("\(store.designGates.count)")
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.muted)
            }

            if store.designGates.isEmpty {
                Text(String(localized: "inbox.design_gates.empty", table: "Inbox"))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                    .padding(12)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
            } else {
                ForEach(store.designGates) { gate in
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Text(gate.nodeId)
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                            Spacer()
                            Text(InboxFormat.localizedDesignGateState(gate.state))
                                .font(AkortTypography.badge)
                                .foregroundStyle(gateStateColor(gate.state))
                        }

                        if let artifact = gate.artifact {
                            Text(artifactSummary(artifact))
                                .font(AkortTypography.mono)
                                .foregroundStyle(AkortColor.body)
                            Text(
                                InboxFormat.render(
                                    String(localized: "inbox.design_gates.artifact_meta", table: "Inbox"),
                                    [
                                        "rev": "\(artifact.revision)",
                                        "digest": artifact.contentDigest
                                    ]
                                )
                            )
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.tertiary)
                        }

                        if let decidedBy = gate.decidedBy {
                            Text(
                                InboxFormat.render(
                                    String(localized: "inbox.design_gates.decided_by", table: "Inbox"),
                                    ["actor": decidedBy]
                                )
                            )
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                        }

                        if let reason = gate.reason, !reason.isEmpty {
                            Text(reason)
                                .font(AkortTypography.body)
                                .foregroundStyle(AkortColor.body)
                        }

                        HStack(spacing: 8) {
                            if let structuralRev = gate.nodeStructuralRevision, let artifact = gate.artifact {
                                if gate.state != .approved {
                                    Button {
                                        Task {
                                            await store.approveDesign(
                                                nodeId: gate.nodeId,
                                                reviewedStructuralRevision: structuralRev,
                                                artifactRevision: artifact.revision,
                                                contentDigest: artifact.contentDigest
                                            )
                                        }
                                    } label: {
                                        Text(String(localized: "inbox.design_gates.approve", table: "Inbox"))
                                            .font(AkortTypography.badge)
                                            .foregroundStyle(AkortColor.ink)
                                            .padding(.horizontal, 10)
                                            .frame(minHeight: AkortMetrics.minHitTarget)
                                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                    }
                                    .disabled(store.isEnvironmentDisconnected)
                                    .accessibilityIdentifier("inbox.design_gate.approve.\(gate.nodeId)")
                                }

                                Button {
                                    store.prefillDraft(store.composerDraft(DraftKeys.reviseFeedback(gate.nodeId)), with: gate.reason ?? "")
                                    reviseTarget = gate
                                } label: {
                                    Text(
                                        gate.state == .pending
                                            ? String(localized: "inbox.design_gates.revise", table: "Inbox")
                                            : String(localized: "inbox.design_gates.reopen_revise", table: "Inbox")
                                    )
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.reconnect)
                                    .padding(.horizontal, 10)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                }
                                .disabled(store.isEnvironmentDisconnected)
                                .accessibilityIdentifier("inbox.design_gate.revise.\(gate.nodeId)")
                            }

                            if gate.canDecide, gate.state != .waived {
                                Button {
                                    store.prefillDraft(store.composerDraft(DraftKeys.waiveReason(gate.nodeId)), with: gate.reason ?? "")
                                    waiveTarget = gate
                                } label: {
                                    Text(String(localized: "inbox.design_gates.waive", table: "Inbox"))
                                        .font(AkortTypography.badge)
                                        .foregroundStyle(AkortColor.muted)
                                        .padding(.horizontal, 10)
                                        .frame(minHeight: AkortMetrics.minHitTarget)
                                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                }
                                .disabled(store.isEnvironmentDisconnected)
                                .accessibilityIdentifier("inbox.design_gate.waive.\(gate.nodeId)")
                            }

                            Spacer()

                            Button {
                                Task { await store.refreshDesignGate(nodeId: gate.nodeId) }
                            } label: {
                                Image(systemName: "arrow.clockwise")
                                    .foregroundStyle(AkortColor.muted)
                                    .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                            }
                            .accessibilityLabel(String(localized: "inbox.design_gates.refresh", table: "Inbox"))
                            .accessibilityIdentifier("inbox.design_gate.refresh.\(gate.nodeId)")
                        }
                    }
                    .padding(14)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(AkortColor.cardEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("inbox.design_gate.\(gate.nodeId)")
                }
            }
        }
        .onChange(of: store.composerEnvironmentId) {
            reviseTarget = nil
            waiveTarget = nil
        }
        .sheet(item: $reviseTarget) { gate in
            let feedback = store.composerDraft(DraftKeys.reviseFeedback(gate.nodeId))
            VStack(alignment: .leading, spacing: 14) {
                Text(String(localized: "inbox.design_gates.revise_sheet_title", table: "Inbox"))
                    .font(AkortTypography.navTitle)
                    .foregroundStyle(AkortColor.ink)
                TextField(
                    String(localized: "inbox.design_gates.revise_placeholder", table: "Inbox"),
                    text: store.draftBinding(feedback.token)
                )
                .font(AkortTypography.editable)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )
                .accessibilityIdentifier("inbox.design_gate.revise_input")

                HStack(spacing: 10) {
                    Button("common.cancel") {
                        store.discardDrafts([feedback.token])
                        reviseTarget = nil
                    }
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.ink)

                    Button(String(localized: "inbox.design_gates.submit_revise", table: "Inbox")) {
                        if let rev = gate.nodeStructuralRevision, let artifact = gate.artifact {
                            store.submitDrafts([feedback.token]) { texts in
                                await store.reviseDesign(
                                    nodeId: gate.nodeId,
                                    reviewedStructuralRevision: rev,
                                    artifactRevision: artifact.revision,
                                    feedback: texts[0]
                                )
                            }
                        }
                        reviseTarget = nil
                    }
                    .disabled(feedback.isBlank)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.onPrimary)
                    .accessibilityIdentifier("inbox.design_gate.revise_submit")
                }
                Spacer()
            }
            .padding(AkortMetrics.sideGutter)
            .background(AkortColor.palette)
            .presentationDetents([.medium])
        }
        .sheet(item: $waiveTarget) { gate in
            let reason = store.composerDraft(DraftKeys.waiveReason(gate.nodeId))
            VStack(alignment: .leading, spacing: 14) {
                Text(String(localized: "inbox.design_gates.waive_sheet_title", table: "Inbox"))
                    .font(AkortTypography.navTitle)
                    .foregroundStyle(AkortColor.ink)
                TextField(
                    String(localized: "inbox.design_gates.waive_placeholder", table: "Inbox"),
                    text: store.draftBinding(reason.token)
                )
                .font(AkortTypography.editable)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )
                .accessibilityIdentifier("inbox.design_gate.waive_input")

                HStack(spacing: 10) {
                    Button("common.cancel") {
                        store.discardDrafts([reason.token])
                        waiveTarget = nil
                    }
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.ink)

                    Button(String(localized: "inbox.design_gates.submit_waive", table: "Inbox")) {
                        if let rev = gate.nodeStructuralRevision {
                            store.submitDrafts([reason.token]) { texts in
                                await store.waiveDesignGate(
                                    nodeId: gate.nodeId,
                                    reviewedStructuralRevision: rev,
                                    reason: texts[0]
                                )
                            }
                        }
                        waiveTarget = nil
                    }
                    .disabled(reason.isBlank)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.onPrimary)
                    .accessibilityIdentifier("inbox.design_gate.waive_submit")
                }
                Spacer()
            }
            .padding(AkortMetrics.sideGutter)
            .background(AkortColor.palette)
            .presentationDetents([.medium])
        }
    }

    private func gateStateColor(_ state: DesignGateState) -> Color {
        switch state {
        case .pending: AkortColor.stateNeedsYou
        case .approved: AkortColor.stateRunning
        case .revise: AkortColor.reconnect
        case .waived: AkortColor.stateDone
        }
    }

    private func artifactSummary(_ artifact: DesignArtifactRecord) -> String {
        switch artifact.source {
        case .path(let path):
            return path
        case .externalRef(let ref):
            return ref
        case .unknown:
            return String(localized: "inbox.design_gates.source_unknown", table: "Inbox")
        }
    }
}

internal struct BrowserBindingsReverseSection: View {
    @Bindable var store: AkortMobileStore

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text(String(localized: "inbox.browser_bindings.title", table: "Inbox"))
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Button {
                    Task { await store.refreshTabBindings() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .foregroundStyle(AkortColor.muted)
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }
                .accessibilityLabel(String(localized: "inbox.browser_bindings.refresh", table: "Inbox"))
                .accessibilityIdentifier("inbox.browser_bindings.refresh")
            }

            if store.tabBindings.isEmpty {
                Text(String(localized: "inbox.browser_bindings.empty", table: "Inbox"))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                    .padding(12)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
            } else {
                ForEach(store.tabBindings) { binding in
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Text(binding.origin)
                                .font(AkortTypography.mono)
                                .foregroundStyle(AkortColor.ink)
                            Spacer()
                            Text(InboxFormat.localizedOriginApproval(binding.externalOriginApproval))
                                .font(AkortTypography.badge)
                                .foregroundStyle(approvalColor(binding.externalOriginApproval))
                        }

                        Text("\(binding.actorId) · \(binding.tabId) · \(InboxFormat.localizedAttachment(binding.attachment))")
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                    }
                    .padding(12)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(AkortColor.cardEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("inbox.browser_binding.\(binding.id)")
                }
            }
        }
    }

    private func approvalColor(_ status: ExternalOriginApproval) -> Color {
        switch status {
        case .notRequired: AkortColor.stateDone
        case .pending: AkortColor.stateNeedsYou
        case .approved: AkortColor.stateRunning
        case .denied: AkortColor.danger
        }
    }
}

internal struct PlanGrantsReverseSection: View {
    @Bindable var store: AkortMobileStore
    let onEditModelPolicy: (ModelApprovalPolicyRecord) -> Void

    @State private var isNewGrantSheetPresented = false
    @State private var newGrantKind: ThreadReadGranteeKind = .agent
    @State private var inspectionsByNode: [String: LaneInspectionRecord] = [:]

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            VStack(alignment: .leading, spacing: 10) {
                Text(String(localized: "inbox.model_policies.title", table: "Inbox"))
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)

                if store.modelApprovalPolicies.isEmpty {
                    Text(String(localized: "inbox.model_policies.empty", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                        .padding(12)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                } else {
                    ForEach(store.modelApprovalPolicies, id: \.policyIdentity) { policy in
                        HStack(spacing: 10) {
                            VStack(alignment: .leading, spacing: 4) {
                                Text("\(policy.roleKey) · \(policy.modelKey)")
                                    .font(AkortTypography.sectionTitle)
                                    .foregroundStyle(AkortColor.ink)
                                Text(
                                    InboxFormat.render(
                                        String(localized: "inbox.model_policies.summary", table: "Inbox"),
                                        [
                                            "state": policy.requireOwnerApproval
                                                ? String(localized: "inbox.model_policies.required", table: "Inbox")
                                                : String(localized: "inbox.model_policies.auto_allowed", table: "Inbox"),
                                            "rev": "\(policy.policyRevision)"
                                        ]
                                    )
                                )
                                .font(AkortTypography.metadata)
                                .foregroundStyle(AkortColor.muted)
                            }
                            Spacer()
                            Button {
                                onEditModelPolicy(policy)
                            } label: {
                                Text(String(localized: "inbox.model_policies.edit", table: "Inbox"))
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.ink)
                                    .padding(.horizontal, 10)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                            .accessibilityIdentifier("inbox.model_policy.edit.\(policy.roleKey).\(policy.modelKey)")
                        }
                        .padding(12)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                                .stroke(AkortColor.cardEdge, lineWidth: 1)
                        )
                    }
                }
            }

            VStack(alignment: .leading, spacing: 10) {
                HStack {
                    Text(String(localized: "inbox.grants.title", table: "Inbox"))
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Spacer()
                    Button {
                        store.prefillDraft(store.composerDraft(DraftKeys.grantThread), with: store.missions.first?.rootThreadId ?? "")
                        newGrantKind = .agent
                        isNewGrantSheetPresented = true
                    } label: {
                        Text(String(localized: "inbox.grants.add", table: "Inbox"))
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.ink)
                            .padding(.horizontal, 10)
                            .frame(minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    }
                    .accessibilityIdentifier("inbox.grants.add")
                }

                if store.threadReadGrants.isEmpty {
                    Text(String(localized: "inbox.grants.empty", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                        .padding(12)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                } else {
                    ForEach(store.threadReadGrants) { grant in
                        let isRevoked = grant.revokedAtMs != nil
                        VStack(alignment: .leading, spacing: 8) {
                            HStack {
                                Text("\(grant.granteeId) (\(InboxFormat.localizedGranteeKind(grant.granteeKind)))")
                                    .font(AkortTypography.sectionTitle)
                                    .foregroundStyle(AkortColor.ink)
                                Spacer()
                                Text(
                                    isRevoked
                                        ? String(localized: "inbox.grants.status_revoked", table: "Inbox")
                                        : String(localized: "inbox.grants.status_active", table: "Inbox")
                                )
                                .font(AkortTypography.badge)
                                .foregroundStyle(isRevoked ? AkortColor.danger : AkortColor.stateRunning)
                            }

                            Text("\(grant.threadId) · \(grant.missionId)")
                                .font(AkortTypography.mono)
                                .foregroundStyle(AkortColor.muted)

                            HStack {
                                if let revokedBy = grant.revokedBy {
                                    Text(
                                        InboxFormat.render(
                                            String(localized: "inbox.grants.revoked_by", table: "Inbox"),
                                            ["actor": revokedBy]
                                        )
                                    )
                                    .font(AkortTypography.metadata)
                                    .foregroundStyle(AkortColor.tertiary)
                                } else {
                                    Text(
                                        InboxFormat.render(
                                            String(localized: "inbox.grants.granted_by", table: "Inbox"),
                                            ["actor": grant.grantedBy]
                                        )
                                    )
                                    .font(AkortTypography.metadata)
                                    .foregroundStyle(AkortColor.tertiary)
                                }

                                Spacer()

                                if isRevoked {
                                    let hasActiveEquivalent = store.threadReadGrants.contains { candidate in
                                        candidate.revokedAtMs == nil
                                            && candidate.threadId == grant.threadId
                                            && candidate.granteeId == grant.granteeId
                                            && candidate.granteeKind == grant.granteeKind
                                    }
                                    if !hasActiveEquivalent {
                                        Button {
                                            Task {
                                                await store.createThreadReadGrant(
                                                    threadId: grant.threadId,
                                                    granteeId: grant.granteeId,
                                                    granteeKind: grant.granteeKind
                                                )
                                            }
                                        } label: {
                                            Text(String(localized: "inbox.grants.regrant", table: "Inbox"))
                                                .font(AkortTypography.badge)
                                                .foregroundStyle(AkortColor.accent)
                                                .padding(.horizontal, 10)
                                                .frame(minHeight: AkortMetrics.minHitTarget)
                                                .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                        }
                                        .disabled(store.isEnvironmentDisconnected)
                                        .accessibilityIdentifier("inbox.grant.regrant.\(grant.id)")
                                    }
                                } else {
                                    Button {
                                        Task { await store.revokeThreadReadGrant(grantId: grant.id) }
                                    } label: {
                                        Text(String(localized: "inbox.grants.revoke", table: "Inbox"))
                                            .font(AkortTypography.badge)
                                            .foregroundStyle(AkortColor.danger)
                                            .padding(.horizontal, 10)
                                            .frame(minHeight: AkortMetrics.minHitTarget)
                                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                    }
                                    .disabled(store.isEnvironmentDisconnected)
                                    .accessibilityIdentifier("inbox.grant.revoke.\(grant.id)")
                                }
                            }
                        }
                        .padding(12)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                                .stroke(AkortColor.cardEdge, lineWidth: 1)
                        )
                        .accessibilityIdentifier("inbox.grant.\(grant.id)")
                    }
                }
            }

            if !store.planAdoptions.isEmpty {
                VStack(alignment: .leading, spacing: 10) {
                    Text(String(localized: "inbox.adoptions.title", table: "Inbox"))
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)

                    ForEach(store.planAdoptions, id: \.adoptionIdentity) { adoption in
                        VStack(alignment: .leading, spacing: 6) {
                            HStack {
                                Text("\(adoption.nodeId) · \(adoption.agentId)")
                                    .font(AkortTypography.sectionTitle)
                                    .foregroundStyle(AkortColor.ink)
                                Spacer()
                                Text(adoption.adoptedAtSha)
                                    .font(AkortTypography.mono)
                                    .foregroundStyle(AkortColor.accent)
                            }

                            if let inspection = inspectionsByNode[adoption.nodeId] {
                                Text(
                                    InboxFormat.render(
                                        String(localized: "inbox.adoptions.inspection_summary", table: "Inbox"),
                                        [
                                            "verdict": inspection.verdict ?? String(localized: "inbox.adoptions.verdict_none", table: "Inbox"),
                                            "rounds": "\(inspection.reviewRounds)",
                                            "blocking": "\(inspection.blockingOpenCount)"
                                        ]
                                    )
                                )
                                .font(AkortTypography.metadata)
                                .foregroundStyle(AkortColor.body)
                            }

                            Button {
                                Task {
                                    if let inspection = await store.inspectLane(nodeId: adoption.nodeId) {
                                        inspectionsByNode[adoption.nodeId] = inspection
                                    }
                                }
                            } label: {
                                Text(String(localized: "inbox.adoptions.inspect_lane", table: "Inbox"))
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.ink)
                                    .padding(.horizontal, 10)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                            .accessibilityIdentifier("inbox.adoption.inspect.\(adoption.nodeId)")
                        }
                        .padding(12)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                                .stroke(AkortColor.cardEdge, lineWidth: 1)
                        )
                    }
                }
            }
        }
        .sheet(isPresented: $isNewGrantSheetPresented) {
            let thread = store.composerDraft(DraftKeys.grantThread)
            let grantee = store.composerDraft(DraftKeys.grantGrantee)
            VStack(alignment: .leading, spacing: 14) {
                Text(String(localized: "inbox.grants.new_sheet_title", table: "Inbox"))
                    .font(AkortTypography.navTitle)
                    .foregroundStyle(AkortColor.ink)

                TextField(
                    String(localized: "inbox.grants.thread_placeholder", table: "Inbox"),
                    text: store.draftBinding(thread.token)
                )
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )

                TextField(
                    String(localized: "inbox.grants.grantee_placeholder", table: "Inbox"),
                    text: store.draftBinding(grantee.token)
                )
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )

                Picker(
                    String(localized: "inbox.grants.grantee_kind_label", table: "Inbox"),
                    selection: $newGrantKind
                ) {
                    Text(InboxFormat.localizedGranteeKind(.agent)).tag(ThreadReadGranteeKind.agent)
                    Text(InboxFormat.localizedGranteeKind(.principal)).tag(ThreadReadGranteeKind.principal)
                }
                .pickerStyle(.segmented)

                HStack(spacing: 10) {
                    Button("common.cancel") {
                        store.discardDrafts([thread.token, grantee.token])
                        isNewGrantSheetPresented = false
                    }
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.ink)

                    Button(String(localized: "inbox.grants.create_confirm", table: "Inbox")) {
                        let kind = newGrantKind
                        store.submitDrafts([thread.token, grantee.token]) { texts in
                            await store.createThreadReadGrant(threadId: texts[0], granteeId: texts[1], granteeKind: kind)
                        }
                        isNewGrantSheetPresented = false
                    }
                    .disabled(thread.isBlank || grantee.isBlank)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.onPrimary)
                    .accessibilityIdentifier("inbox.grants.create_submit")
                }
                Spacer()
            }
            .padding(AkortMetrics.sideGutter)
            .background(AkortColor.palette)
            .presentationDetents([.medium])
        }
    }
}

private extension ModelApprovalPolicyRecord {
    var policyIdentity: String { "\(roleKey):\(modelKey)" }
}

private extension PlanAdoptionRecord {
    var adoptionIdentity: String { "\(nodeId):\(agentId)" }
}
