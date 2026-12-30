import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

public enum InboxFilter: String, CaseIterable, Identifiable {
    case all
    case blocking
    case other

    public var id: String { rawValue }

    public var labelKey: LocalizedStringKey {
        switch self {
        case .all: "inbox.filter.all"
        case .blocking: "inbox.filter.blocking"
        case .other: "inbox.filter.other"
        }
    }
}

private enum InboxCategoryFilter: String, CaseIterable, Identifiable {
    case all
    case modelApprovals
    case browserOrigins
    case decisionsAndGrants

    var id: String { rawValue }

    var label: String {
        switch self {
        case .all:
            return String(localized: "inbox.category.all", table: "Inbox")
        case .modelApprovals:
            return String(localized: "inbox.category.model_approvals", table: "Inbox")
        case .browserOrigins:
            return String(localized: "inbox.category.browser_origins", table: "Inbox")
        case .decisionsAndGrants:
            return String(localized: "inbox.category.decisions_grants", table: "Inbox")
        }
    }
}

private struct RecentInboxDecision: Identifiable, Equatable {
    let id: String
    let title: String
    let kind: NeedsYouKind
    let outcomeLabel: String
}

private struct ModelPolicySheetSelection: Identifiable {
    let id: String
    let policy: ModelApprovalPolicyRecord
}

public struct InboxView: View {
    @Bindable public var store: AkortMobileStore

    @State private var filter: InboxFilter = .all
    @State private var categoryFilter: InboxCategoryFilter = .all
    @State private var selectedOptionByRequest: [String: String] = [:]
    @State private var copiedNoticeRequestId: String?
    @State private var recentDecisions: [RecentInboxDecision] = []
    @State private var editingModelPolicy: ModelPolicySheetSelection?

    public init(store: AkortMobileStore) {
        self.store = store
    }

    private var filteredItems: [NeedsYouItem] {
        let sorted = store.needsYouItems.sorted { lhs, rhs in
            if lhs.isBlocking != rhs.isBlocking { return lhs.isBlocking && !rhs.isBlocking }
            return lhs.requestId < rhs.requestId
        }
        let urgencyFiltered: [NeedsYouItem]
        switch filter {
        case .all: urgencyFiltered = sorted
        case .blocking: urgencyFiltered = sorted.filter(\.isBlocking)
        case .other: urgencyFiltered = sorted.filter { !$0.isBlocking }
        }
        switch categoryFilter {
        case .all:
            return urgencyFiltered
        case .modelApprovals:
            return urgencyFiltered.filter { $0.kind == .modelApproval }
        case .browserOrigins:
            return urgencyFiltered.filter { $0.kind == .browserOrigin }
        case .decisionsAndGrants:
            return urgencyFiltered.filter { $0.kind != .modelApproval && $0.kind != .browserOrigin }
        }
    }

    public var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 12) {
                if let errorMessage = store.lastBridgeError, !errorMessage.isEmpty {
                    HStack(spacing: 8) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(AkortColor.stateFailed)
                        Text(errorMessage)
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.ink)
                        Spacer()
                        Button {
                            store.lastBridgeError = nil
                        } label: {
                            Image(systemName: "xmark")
                                .foregroundStyle(AkortColor.muted)
                                .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                        }
                        .accessibilityLabel(String(localized: "inbox.error.dismiss", table: "Inbox"))
                    }
                    .padding(12)
                    .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .accessibilityIdentifier("inbox.error.banner")
                }

                OfflineOutboxSection(store: store)

                HStack(spacing: 8) {
                    ForEach(InboxFilter.allCases) { item in
                        Button {
                            filter = item
                        } label: {
                            Text(item.labelKey)
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(filter == item ? AkortColor.ink : AkortColor.muted)
                                .frame(maxWidth: .infinity, minHeight: AkortMetrics.segmentedFilterHeight)
                                .background(
                                    filter == item ? AkortColor.raised : AkortColor.panel,
                                    in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                                )
                        }
                        .accessibilityIdentifier("inbox.filter.\(item.rawValue)")
                    }
                }

                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        ForEach(InboxCategoryFilter.allCases) { category in
                            Button {
                                categoryFilter = category
                            } label: {
                                Text(category.label)
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(categoryFilter == category ? AkortColor.ink : AkortColor.muted)
                                    .padding(.horizontal, 12)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(
                                        categoryFilter == category ? AkortColor.raised : AkortColor.panel,
                                        in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                                    )
                            }
                            .accessibilityIdentifier("inbox.category.\(category.rawValue)")
                        }
                    }
                }

                if filteredItems.isEmpty {
                    Text(String(localized: "inbox.empty_queue", table: "Inbox"))
                        .font(AkortTypography.body)
                        .foregroundStyle(AkortColor.muted)
                        .padding(14)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                        .accessibilityIdentifier("inbox.empty")
                } else {
                    ForEach(Array(filteredItems.enumerated()), id: \.element.id) { index, item in
                        let isPrimaryHost = index == 0 && item.desktopOutcome == nil
                        if item.kind == .modelApproval, let detail = item.modelApproval {
                            ScarceModelApprovalCard(
                                item: item,
                                detail: detail,
                                isPrimaryCtaHost: isPrimaryHost,
                                isOffline: store.isEnvironmentDisconnected,
                                copiedNotice: copiedNoticeRequestId == item.requestId,
                                onCopyUnsent: {
                                    copyUnsentReply(for: item)
                                },
                                onApprove: { binding in
                                    Task {
                                        await store.approveModel(requestId: item.requestId, binding: binding)
                                        if !store.needsYouItems.contains(where: { $0.requestId == item.requestId }) {
                                            recordRecentDecision(
                                                item: item,
                                                outcome: String(localized: "inbox.recent.approved_model", table: "Inbox")
                                            )
                                        }
                                    }
                                },
                                onDeny: {
                                    Task {
                                        await store.denyModel(requestId: item.requestId)
                                        if !store.needsYouItems.contains(where: { $0.requestId == item.requestId }) {
                                            recordRecentDecision(
                                                item: item,
                                                outcome: String(localized: "inbox.recent.denied_model", table: "Inbox")
                                            )
                                        }
                                    }
                                },
                                onManagePolicy: { roleKey, modelKey in
                                    openModelPolicyEditor(roleKey: roleKey, modelKey: modelKey)
                                }
                            )
                        } else if item.kind == .browserOrigin, let detail = item.browserOrigin {
                            BrowserOriginApprovalCard(
                                item: item,
                                detail: detail,
                                isPrimaryCtaHost: isPrimaryHost,
                                isOffline: store.isEnvironmentDisconnected,
                                copiedNotice: copiedNoticeRequestId == item.requestId,
                                onCopyUnsent: {
                                    copyUnsentReply(for: item)
                                },
                                onDecision: { decision in
                                    Task {
                                        await store.answerBrowserOriginApproval(requestId: item.requestId, decision: decision)
                                        if !store.needsYouItems.contains(where: { $0.requestId == item.requestId }) {
                                            recordRecentDecision(
                                                item: item,
                                                outcome: localizedBrowserDecision(decision)
                                            )
                                        }
                                    }
                                }
                            )
                        } else {
                            let reply = store.composerDraft(DraftKeys.reply(item.requestId))
                            DecisionCardView(
                                item: item,
                                isPrimaryCtaHost: isPrimaryHost,
                                isOffline: store.isEnvironmentDisconnected,
                                selectedOptionId: Binding(
                                    get: { selectedOptionByRequest[item.requestId] },
                                    set: { selectedOptionByRequest[item.requestId] = $0 }
                                ),
                                customReply: Binding(
                                    get: { store.drafts[reply.token.slot].text },
                                    set: { newValue in
                                        store.updateDraft(reply.token, text: newValue)
                                        if !newValue.isEmpty {
                                            selectedOptionByRequest[item.requestId] = nil
                                        }
                                    }
                                ),
                                copiedNotice: copiedNoticeRequestId == item.requestId,
                                onCopyUnsent: {
                                    copyUnsentReply(for: item)
                                },
                                onSend: { answer, optionKey in
                                    let requestId = item.requestId
                                    // Without an option the answer is the text the card shows.
                                    let sending = optionKey == nil
                                        ? store.submitDrafts([reply.token]) { texts in
                                            await store.submitNeedsYouAnswerAsync(requestId: requestId, answer: texts[0])
                                        }
                                        : Task { await store.submitNeedsYouAnswerAsync(requestId: requestId, answer: answer, optionKey: optionKey) }
                                    Task {
                                        _ = await sending.value
                                        if !store.needsYouItems.contains(where: { $0.requestId == item.requestId }) {
                                            recordRecentDecision(item: item, outcome: answer)
                                        }
                                    }
                                }
                            )
                        }
                    }
                }

                if !recentDecisions.isEmpty {
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Text(String(localized: "inbox.recent.title", table: "Inbox"))
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                            Spacer()
                            Button {
                                recentDecisions.removeAll()
                            } label: {
                                Text(String(localized: "inbox.recent.clear", table: "Inbox"))
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.muted)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                            }
                            .accessibilityIdentifier("inbox.recent.clear")
                        }

                        ForEach(recentDecisions) { entry in
                            HStack(spacing: 8) {
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(entry.title)
                                        .font(AkortTypography.body)
                                        .foregroundStyle(AkortColor.ink)
                                    Text("\(InboxFormat.localizedKind(entry.kind)) · \(entry.outcomeLabel)")
                                        .font(AkortTypography.metadata)
                                        .foregroundStyle(AkortColor.stateDone)
                                }
                                Spacer()
                            }
                            .padding(10)
                            .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        }
                    }
                    .accessibilityIdentifier("inbox.recent.section")
                }

                DesignGatesSection(store: store)
                BrowserBindingsReverseSection(store: store)
                PlanGrantsReverseSection(store: store) { policy in
                    editingModelPolicy = ModelPolicySheetSelection(
                        id: "\(policy.roleKey):\(policy.modelKey)",
                        policy: policy
                    )
                }
            }
            .padding(.horizontal, AkortMetrics.sideGutter)
            .padding(.vertical, 12)
        }
        .background(AkortColor.bg)
        .navigationTitle("tab.needs_you")
        .onChange(of: store.composerEnvironmentId) {
            selectedOptionByRequest = [:]
            editingModelPolicy = nil
        }
        .sheet(item: $editingModelPolicy) { selection in
            ModelApprovalPolicyEditorSheet(
                store: store,
                initialPolicy: selection.policy,
                onClose: { editingModelPolicy = nil }
            )
        }
    }

    private func copyUnsentReply(for item: NeedsYouItem) {
        let typed = store.composerDraft(DraftKeys.reply(item.requestId)).text
        let unsent = typed.isEmpty ? (item.desktopOutcome ?? item.title) : typed
        #if canImport(UIKit)
        UIPasteboard.general.string = unsent
        #endif
        copiedNoticeRequestId = item.requestId
    }

    private func recordRecentDecision(item: NeedsYouItem, outcome: String) {
        recentDecisions.removeAll { $0.id == item.requestId }
        recentDecisions.insert(
            RecentInboxDecision(id: item.requestId, title: item.title, kind: item.kind, outcomeLabel: outcome),
            at: 0
        )
    }

    private func openModelPolicyEditor(roleKey: String, modelKey: String) {
        let policy: ModelApprovalPolicyRecord
        if let existing = store.modelApprovalPolicies.first(where: { $0.roleKey == roleKey && $0.modelKey == modelKey }) {
            policy = existing
        } else {
            policy = ModelApprovalPolicyRecord(
                roleKey: roleKey,
                modelKey: modelKey,
                requireOwnerApproval: true,
                minRemainingQuotaPct: nil,
                policyRevision: 0
            )
        }
        editingModelPolicy = ModelPolicySheetSelection(id: "\(roleKey):\(modelKey)", policy: policy)
    }

    private func localizedBrowserDecision(_ decision: ApprovalDecision) -> String {
        switch decision {
        case .allowOnce:
            return String(localized: "inbox.browser.allow_once", table: "Inbox")
        case .allowScope:
            return String(localized: "inbox.browser.allow_scope", table: "Inbox")
        case .deny:
            return String(localized: "inbox.browser.deny", table: "Inbox")
        }
    }
}

private struct DecisionCardView: View {
    let item: NeedsYouItem
    let isPrimaryCtaHost: Bool
    let isOffline: Bool
    @Binding var selectedOptionId: String?
    @Binding var customReply: String
    let copiedNotice: Bool
    let onCopyUnsent: () -> Void
    let onSend: (String, String?) -> Void

    private var acceptsCustomReply: Bool { item.kind != .actionPrompt }

    private var resolvedOptionKey: String? {
        let trimmed = customReply.trimmingCharacters(in: .whitespacesAndNewlines)
        if acceptsCustomReply && !trimmed.isEmpty { return nil }
        guard let id = selectedOptionId else { return nil }
        return item.options.first(where: { $0.id == id })?.id
    }

    private var resolvedAnswer: String {
        let trimmed = customReply.trimmingCharacters(in: .whitespacesAndNewlines)
        if acceptsCustomReply && !trimmed.isEmpty { return trimmed }
        if let id = resolvedOptionKey,
           let match = item.options.first(where: { $0.id == id }) {
            return match.label
        }
        return ""
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 6) {
                Text("\(item.project) · \(item.mission)")
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.accent)
                Spacer()
                Text(InboxFormat.localizedKind(item.kind))
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.muted)
                Text("\(item.machine) · \(item.ageLabel)")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.tertiary)
            }

            Text(item.title)
                .font(AkortTypography.sectionTitle)
                .foregroundStyle(AkortColor.ink)

            Text(item.evidenceSummary)
                .font(AkortTypography.body)
                .foregroundStyle(AkortColor.body)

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

                ForEach(item.options) { option in
                    let isSelected = selectedOptionId == option.id
                    Button {
                        selectedOptionId = option.id
                    } label: {
                        HStack(spacing: 10) {
                            Image(systemName: isSelected ? "largecircle.fill.circle" : "circle")
                                .foregroundStyle(isSelected ? AkortColor.primary : AkortColor.muted)
                            Text(option.label)
                                .font(AkortTypography.body)
                                .foregroundStyle(AkortColor.ink)
                            Spacer()
                        }
                        .padding(.horizontal, 10)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(
                            isSelected ? AkortColor.raised : AkortColor.bg,
                            in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                        )
                    }
                    .buttonStyle(.plain)
                }

                if acceptsCustomReply {
                    TextField("inbox.custom_placeholder", text: $customReply)
                        .font(AkortTypography.editable)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                .stroke(AkortColor.inputEdge, lineWidth: 1)
                        )
                        .accessibilityIdentifier("inbox.custom_input.\(item.requestId)")
                }

                Button {
                    onSend(resolvedAnswer, resolvedOptionKey)
                } label: {
                    Text("inbox.send_answer")
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(isPrimaryCtaHost ? AkortColor.onPrimary : AkortColor.ink)
                        .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                        .background(
                            isPrimaryCtaHost ? AkortColor.primary : AkortColor.tray,
                            in: RoundedRectangle(cornerRadius: 12, style: .continuous)
                        )
                }
                .disabled(resolvedAnswer.isEmpty || isOffline)
                .accessibilityIdentifier("inbox.send.\(item.requestId)")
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
