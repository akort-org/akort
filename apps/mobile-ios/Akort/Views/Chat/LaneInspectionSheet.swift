import Foundation
import SwiftUI

public struct LaneInspectionSheet: View {
    @Bindable public var store: AkortMobileStore
    public let planNodeId: String
    public let agentId: String?
    public let nodeTitle: String
    public let onDismiss: () -> Void

    @State private var inspection: LaneInspectionRecord?
    @State private var isLoading: Bool = true
    @State private var isAdopting: Bool = false

    public init(
        store: AkortMobileStore,
        planNodeId: String,
        agentId: String? = nil,
        nodeTitle: String,
        onDismiss: @escaping () -> Void
    ) {
        self.store = store
        self.planNodeId = planNodeId
        self.agentId = agentId
        self.nodeTitle = nodeTitle
        self.onDismiss = onDismiss
    }

    private var matchingGate: DesignGateRecord? {
        store.designGates.first { $0.nodeId == planNodeId }
    }

    private var matchingAdoption: PlanAdoptionRecord? {
        inspection?.adoption ?? store.planAdoptions.first { $0.nodeId == planNodeId }
    }

    public var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                HStack {
                    VStack(alignment: .leading, spacing: 2) {
                        Text(String(localized: "chat.tree.lane_sheet_title", table: "Chat"))
                            .font(AkortTypography.navTitle)
                            .foregroundStyle(AkortColor.ink)
                        Text(nodeTitle)
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                    }
                    Spacer()
                    Button(String(localized: "chat.common.close", table: "Chat"), action: onDismiss)
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }

                if isLoading {
                    HStack(spacing: 8) {
                        ProgressView()
                            .tint(AkortColor.accent)
                        Text(String(localized: "chat.tree.lane_loading", table: "Chat"))
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                    }
                    .padding(12)
                } else if let inspection {
                    VStack(alignment: .leading, spacing: 8) {
                        metricRow(
                            label: String(localized: "chat.tree.lane_untriaged", table: "Chat"),
                            value: "\(inspection.untriagedCount)",
                            highlight: inspection.untriagedCount > 0 ? AkortColor.stateNeedsYou : AkortColor.ink
                        )
                        metricRow(
                            label: String(localized: "chat.tree.lane_blocking", table: "Chat"),
                            value: "\(inspection.blockingOpenCount)",
                            highlight: inspection.blockingOpenCount > 0 ? AkortColor.stateFailed : AkortColor.stateRunning
                        )
                        metricRow(
                            label: String(localized: "chat.tree.lane_review_rounds", table: "Chat"),
                            value: "\(inspection.reviewRounds)",
                            highlight: AkortColor.ink
                        )
                        if let verdict = inspection.verdict, !verdict.isEmpty {
                            metricRow(
                                label: String(localized: "chat.tree.lane_verdict", table: "Chat"),
                                value: verdict,
                                highlight: AkortColor.accent
                            )
                        }
                        if let reviewedSha = inspection.reviewedSha, !reviewedSha.isEmpty {
                            metricRow(
                                label: String(localized: "chat.tree.lane_reviewed_sha", table: "Chat"),
                                value: reviewedSha,
                                highlight: AkortColor.muted,
                                monospace: true
                            )
                        }
                        if let structuralRev = inspection.nodeStructuralRevision {
                            metricRow(
                                label: String(localized: "chat.tree.lane_structural_rev", table: "Chat"),
                                value: "\(structuralRev)",
                                highlight: AkortColor.muted
                            )
                        }
                        if let adoption = matchingAdoption {
                            metricRow(
                                label: String(localized: "chat.tree.lane_adopted_sha", table: "Chat"),
                                value: adoption.adoptedAtSha,
                                highlight: AkortColor.stateRunning,
                                monospace: true
                            )
                        }
                    }
                    .padding(12)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(AkortColor.cardEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("tree.lane.metrics.\(planNodeId)")
                } else {
                    Text(String(localized: "chat.tree.lane_unavailable", table: "Chat"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                        .padding(12)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                }

                if store.isEnvironmentDisconnected {
                    Text(String(localized: "chat.common.offline_action_disabled", table: "Chat"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.reconnect)
                }

                if let agentId, !agentId.isEmpty {
                    Button {
                        Task { await adopt(agentId: agentId) }
                    } label: {
                        Text(String(localized: "chat.tree.lane_adopt_button", table: "Chat"))
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.ink)
                            .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    }
                    .disabled(store.isEnvironmentDisconnected || isAdopting)
                    .accessibilityIdentifier("tree.lane.adopt.\(planNodeId)")
                }

                if let gate = matchingGate {
                    DesignPreviewCardView(store: store, gate: gate)
                }
            }
            .padding(AkortMetrics.sideGutter)
        }
        .background(AkortColor.palette)
        .accessibilityIdentifier("tree.lane.sheet.\(planNodeId)")
        .task(id: planNodeId) {
            await loadInspection()
        }
    }

    private func metricRow(
        label: String,
        value: String,
        highlight: Color,
        monospace: Bool = false
    ) -> some View {
        HStack {
            Text(label)
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.muted)
            Spacer()
            Text(value)
                .font(monospace ? AkortTypography.mono : AkortTypography.sectionTitle)
                .foregroundStyle(highlight)
        }
    }

    private func loadInspection() async {
        isLoading = true
        async let inspected = store.inspectLane(nodeId: planNodeId)
        await store.refreshDesignGate(nodeId: planNodeId)
        inspection = await inspected
        isLoading = false
    }

    private func adopt(agentId: String) async {
        isAdopting = true
        defer { isAdopting = false }
        await store.adoptAgent(nodeId: planNodeId, agentId: agentId)
        inspection = await store.inspectLane(nodeId: planNodeId)
    }
}
