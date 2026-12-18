import Foundation
import SwiftUI

public enum RouteTargetMapper {
    public static func routeTarget(from entry: FallbackEntry) -> RouteTargetRecord {
        let trimmedEffort = entry.effort.trimmingCharacters(in: .whitespacesAndNewlines)
        // AkortBridge displays an absent effort as "default" and maps it back to nil on save.
        let effortKey: String? = (trimmedEffort.isEmpty || trimmedEffort.caseInsensitiveCompare("default") == .orderedSame)
            ? nil
            : trimmedEffort
        return RouteTargetRecord(
            environmentId: entry.environmentId,
            harnessKey: entry.harnessId,
            modelKey: entry.model,
            poolKey: entry.poolLabel,
            effortKey: effortKey,
            executionMode: entry.executionMode
        )
    }
}

public struct ContextHandoffNoticeView: View {
    public let notice: HandoffNoticeRecord
    public let compact: Bool

    public init(notice: HandoffNoticeRecord, compact: Bool = false) {
        self.notice = notice
        self.compact = compact
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: compact ? 4 : 8) {
            HStack(spacing: 6) {
                Image(systemName: "arrow.triangle.swap")
                    .foregroundStyle(AkortColor.accent)
                Text(String(localized: "chat.handoff.title", table: "Chat"))
                    .font(compact ? AkortTypography.badge : AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Text(Self.reasonLabel(notice.reason))
                    .font(AkortTypography.badge)
                    .foregroundStyle(reasonColor(notice.reason))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 2)
                    .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            }

            Text(
                String.localizedStringWithFormat(
                    String(localized: "chat.handoff.route_transition", table: "Chat"),
                    Self.routeSummary(notice.fromRoute),
                    Self.routeSummary(notice.toRoute)
                )
            )
            .font(AkortTypography.metadata)
            .foregroundStyle(AkortColor.body)

            if !compact {
                HStack(spacing: 8) {
                    if let cacheImpact = notice.cacheImpact {
                        Text(Self.cacheImpactLabel(cacheImpact))
                            .font(AkortTypography.badge)
                            .foregroundStyle(cacheImpact == .cold ? AkortColor.reconnect : AkortColor.stateRunning)
                            .padding(.horizontal, 8)
                            .padding(.vertical, 3)
                            .background(AkortColor.nav, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                    }

                    if let contextPolicy = notice.contextPolicy {
                        Text(Self.contextPolicyLabel(contextPolicy))
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.muted)
                            .padding(.horizontal, 8)
                            .padding(.vertical, 3)
                            .background(AkortColor.nav, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                    }

                    if let artifactId = notice.artifactId, !artifactId.isEmpty {
                        Text(
                            String.localizedStringWithFormat(
                                String(localized: "chat.handoff.artifact_ref", table: "Chat"),
                                artifactId
                            )
                        )
                        .font(AkortTypography.mono)
                        .foregroundStyle(AkortColor.tertiary)
                        .lineLimit(1)
                    }
                }

                Text(
                    String.localizedStringWithFormat(
                        String(localized: "chat.handoff.accounts_transition", table: "Chat"),
                        notice.fromAccountKey,
                        notice.toAccountKey,
                        "\(notice.pinGeneration)"
                    )
                )
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.muted)

                if let stats = notice.summaryStats {
                    Text(
                        String.localizedStringWithFormat(
                            String(localized: "chat.handoff.stats_summary", table: "Chat"),
                            "\(stats.turnsCompacted)",
                            "\(stats.tokensBefore)",
                            "\(stats.tokensAfter)",
                            "\(stats.filesTouched)"
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.tertiary)
                }
            }
        }
        .padding(compact ? 8 : 10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .stroke(AkortColor.accent.opacity(0.35), lineWidth: 1)
        )
        .accessibilityIdentifier("chat.handoff.notice.\(notice.pinGeneration)")
    }

    public static func routeSummary(_ route: RouteTargetRecord) -> String {
        let modeText: String = switch route.executionMode {
        case .localExecution:
            String(localized: "chat.handoff.exec_mode.local", table: "Chat")
        case .remoteInference:
            String(localized: "chat.handoff.exec_mode.remote", table: "Chat")
        }
        var parts = [route.modelKey, route.poolKey]
        if let effort = route.effortKey, !effort.isEmpty {
            parts.append(effort)
        }
        parts.append(modeText)
        return parts.joined(separator: " · ")
    }

    public static func reasonLabel(_ reason: HandoffReason) -> String {
        switch reason {
        case .manual: String(localized: "chat.handoff.reason.manual", table: "Chat")
        case .quota: String(localized: "chat.handoff.reason.quota", table: "Chat")
        case .outage: String(localized: "chat.handoff.reason.outage", table: "Chat")
        case .failback: String(localized: "chat.handoff.reason.failback", table: "Chat")
        }
    }

    public static func cacheImpactLabel(_ impact: CacheImpact) -> String {
        switch impact {
        case .warm: String(localized: "chat.handoff.cache.warm", table: "Chat")
        case .partial: String(localized: "chat.handoff.cache.partial", table: "Chat")
        case .cold: String(localized: "chat.handoff.cache.cold", table: "Chat")
        }
    }

    public static func contextPolicyLabel(_ policy: ContextPolicy) -> String {
        switch policy {
        case .keep: String(localized: "chat.handoff.policy.keep", table: "Chat")
        case .compact: String(localized: "chat.handoff.policy.compact", table: "Chat")
        case .fresh: String(localized: "chat.handoff.policy.fresh", table: "Chat")
        }
    }

    private func reasonColor(_ reason: HandoffReason) -> Color {
        switch reason {
        case .manual: AkortColor.accent
        case .quota: AkortColor.stateNeedsYou
        case .outage: AkortColor.reconnect
        case .failback: AkortColor.stateRunning
        }
    }
}

public struct AgentHandoffControlSheet: View {
    @Bindable public var store: AkortMobileStore
    public let agentId: String?
    public let agentTitle: String
    public let missionId: String
    public let latestHandoff: HandoffNoticeRecord?
    public let onDismiss: () -> Void

    @State private var selectedEntryId: String = ""
    @State private var applyTiming: ApplyTiming = .nextTurn
    @State private var contextPolicy: ContextPolicy = .compact
    @State private var isSubmitting: Bool = false
    @State private var statusFeedback: (isError: Bool, message: String)?

    public init(
        store: AkortMobileStore,
        agentId: String?,
        agentTitle: String,
        missionId: String,
        latestHandoff: HandoffNoticeRecord?,
        onDismiss: @escaping () -> Void
    ) {
        self.store = store
        self.agentId = agentId
        self.agentTitle = agentTitle
        self.missionId = missionId
        self.latestHandoff = latestHandoff
        self.onDismiss = onDismiss
    }

    private var routeEntries: [FallbackEntry] {
        store.fallbackPolicy?.entries ?? []
    }

    private var validPinGeneration: UInt64? {
        guard let pinGen = latestHandoff?.pinGeneration, pinGen > 0 else { return nil }
        return pinGen
    }

    private var canSubmitAgentAction: Bool {
        agentId != nil && !store.isEnvironmentDisconnected && !isSubmitting
    }

    public var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(String(localized: "chat.handoff.controls.title", table: "Chat"))
                            .font(AkortTypography.navTitle)
                            .foregroundStyle(AkortColor.ink)
                        Text(agentTitle)
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                    }
                    Spacer()
                    Button(String(localized: "chat.common.close", table: "Chat"), action: onDismiss)
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }

                if let latestHandoff {
                    ContextHandoffNoticeView(notice: latestHandoff, compact: false)
                }

                if store.isEnvironmentDisconnected {
                    Text(String(localized: "chat.common.offline_action_disabled", table: "Chat"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.reconnect)
                } else if agentId == nil {
                    Text(String(localized: "chat.handoff.controls.agent_unavailable", table: "Chat"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.reconnect)
                }

                if let statusFeedback {
                    Text(statusFeedback.message)
                        .font(AkortTypography.metadata)
                        .foregroundStyle(statusFeedback.isError ? AkortColor.danger : AkortColor.stateRunning)
                }

                // Section 1: Switch agent route
                VStack(alignment: .leading, spacing: 8) {
                    Text(String(localized: "chat.handoff.controls.route_section", table: "Chat"))
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)

                    if routeEntries.isEmpty {
                        Text(String(localized: "chat.handoff.controls.no_routes", table: "Chat"))
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                    } else {
                        ForEach(routeEntries) { entry in
                            let isSelected = (selectedEntryId.isEmpty ? routeEntries.first?.id : selectedEntryId) == entry.id
                            Button {
                                selectedEntryId = entry.id
                            } label: {
                                HStack {
                                    VStack(alignment: .leading, spacing: 2) {
                                        Text(entry.model)
                                            .font(AkortTypography.body)
                                            .foregroundStyle(AkortColor.ink)
                                        Text("\(entry.harnessDisplay) · \(entry.poolLabel) · \(entry.effort)")
                                            .font(AkortTypography.metadata)
                                            .foregroundStyle(AkortColor.muted)
                                    }
                                    Spacer()
                                    if isSelected {
                                        Image(systemName: "checkmark.circle.fill")
                                            .foregroundStyle(AkortColor.accent)
                                    }
                                }
                                .padding(10)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                                .background(
                                    isSelected ? AkortColor.raised : AkortColor.panel,
                                    in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                                )
                                .overlay(
                                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                                        .stroke(isSelected ? AkortColor.focus : AkortColor.cardEdge, lineWidth: 1)
                                )
                            }
                            .buttonStyle(.plain)
                            .accessibilityIdentifier("handoff.route.option.\(entry.id)")
                        }
                    }

                    Text(String(localized: "chat.handoff.controls.timing_label", table: "Chat"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)

                    HStack(spacing: 8) {
                        timingChip(.nextTurn, label: String(localized: "chat.handoff.timing.next_turn", table: "Chat"))
                        timingChip(.immediate, label: String(localized: "chat.handoff.timing.immediate", table: "Chat"))
                    }

                    Text(String(localized: "chat.handoff.policy.label", table: "Chat"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)

                    HStack(spacing: 8) {
                        policyChip(.compact)
                        policyChip(.keep)
                        policyChip(.fresh)
                    }

                    Button {
                        Task { await applyRouteSwitch() }
                    } label: {
                        Text(String(localized: "chat.handoff.action.apply_route", table: "Chat"))
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.onPrimary)
                            .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    }
                    .disabled(!canSubmitAgentAction || routeEntries.isEmpty)
                    .accessibilityIdentifier("handoff.action.switch_route")
                }

                // Section 2: Restart & failback
                VStack(alignment: .leading, spacing: 8) {
                    Text(String(localized: "chat.handoff.controls.restart_section", table: "Chat"))
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)

                    HStack(spacing: 8) {
                        Button {
                            Task { await restartCurrentAgent() }
                        } label: {
                            Text(String(localized: "chat.handoff.action.restart", table: "Chat"))
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                                .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                                .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        }
                        .disabled(!canSubmitAgentAction)
                        .accessibilityIdentifier("handoff.action.restart")

                        Button {
                            Task { await failbackCurrentAgent() }
                        } label: {
                            Text(String(localized: "chat.handoff.action.failback", table: "Chat"))
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                                .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                                .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        }
                        .disabled(!canSubmitAgentAction || validPinGeneration == nil)
                        .accessibilityIdentifier("handoff.action.failback")
                    }

                    if validPinGeneration == nil {
                        Text(String(localized: "chat.handoff.controls.failback_requires_pin", table: "Chat"))
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                    }
                }

                // Section 3: Cross-host mission handoff requires a host-issued checkpoint & owner epoch fence.
                VStack(alignment: .leading, spacing: 6) {
                    Text(String(localized: "chat.handoff.controls.mission_section", table: "Chat"))
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Text(String(localized: "chat.handoff.controls.mission_unavailable", table: "Chat"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                }
            }
            .padding(AkortMetrics.sideGutter)
        }
        .background(AkortColor.palette)
        .accessibilityIdentifier("handoff.controls.sheet")
    }

    private func timingChip(_ timing: ApplyTiming, label: String) -> some View {
        Button {
            applyTiming = timing
        } label: {
            Text(label)
                .font(AkortTypography.badge)
                .foregroundStyle(applyTiming == timing ? AkortColor.ink : AkortColor.muted)
                .padding(.horizontal, 10)
                .frame(minHeight: AkortMetrics.minHitTarget)
                .background(
                    applyTiming == timing ? AkortColor.raised : AkortColor.panel,
                    in: RoundedRectangle(cornerRadius: 8, style: .continuous)
                )
        }
        .buttonStyle(.plain)
    }

    private func policyChip(_ policy: ContextPolicy) -> some View {
        Button {
            contextPolicy = policy
        } label: {
            Text(ContextHandoffNoticeView.contextPolicyLabel(policy))
                .font(AkortTypography.badge)
                .foregroundStyle(contextPolicy == policy ? AkortColor.ink : AkortColor.muted)
                .padding(.horizontal, 10)
                .frame(minHeight: AkortMetrics.minHitTarget)
                .background(
                    contextPolicy == policy ? AkortColor.raised : AkortColor.panel,
                    in: RoundedRectangle(cornerRadius: 8, style: .continuous)
                )
        }
        .buttonStyle(.plain)
    }

    private func recordActionOutcome() {
        if let err = store.lastBridgeError, !err.isEmpty {
            statusFeedback = (
                true,
                String.localizedStringWithFormat(
                    String(localized: "chat.handoff.controls.failed", table: "Chat"),
                    err
                )
            )
        } else {
            statusFeedback = (false, String(localized: "chat.handoff.controls.submitted", table: "Chat"))
        }
    }

    private func applyRouteSwitch() async {
        guard let agentId else { return }
        let entry = routeEntries.first { $0.id == selectedEntryId } ?? routeEntries.first
        guard let entry else { return }
        let target = RouteTargetMapper.routeTarget(from: entry)
        isSubmitting = true
        statusFeedback = nil
        defer { isSubmitting = false }
        await store.switchAgentRoute(
            agentId: agentId,
            target: target,
            applyTiming: applyTiming,
            contextPolicy: contextPolicy
        )
        recordActionOutcome()
    }

    private func restartCurrentAgent() async {
        guard let agentId else { return }
        isSubmitting = true
        statusFeedback = nil
        defer { isSubmitting = false }
        await store.restartAgent(agentId: agentId, contextPolicy: contextPolicy)
        recordActionOutcome()
    }

    private func failbackCurrentAgent() async {
        guard let agentId, let pinGeneration = validPinGeneration else { return }
        isSubmitting = true
        statusFeedback = nil
        defer { isSubmitting = false }
        await store.failbackAgent(agentId: agentId, pinGeneration: pinGeneration)
        recordActionOutcome()
    }
}
