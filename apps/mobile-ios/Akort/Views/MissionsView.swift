import Foundation
import SwiftUI

public struct MissionsView: View {
    @Bindable public var store: AkortMobileStore
    public let onOpenNeedsYou: () -> Void

    @State private var searchQuery: String = ""
    @State private var isNewMissionPresented: Bool = false
    @State private var handoffSheetTarget: MissionHandoffTarget?
    @State private var cachedHandoffsByThread: [String: HandoffNoticeRecord] = [:]

    public init(store: AkortMobileStore, onOpenNeedsYou: @escaping () -> Void) {
        self.store = store
        self.onOpenNeedsYou = onOpenNeedsYou
    }

    private var filteredMissions: [MissionRow] {
        let trimmed = searchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return store.missions }
        return store.missions.filter {
            $0.project.localizedCaseInsensitiveContains(trimmed)
                || $0.title.localizedCaseInsensitiveContains(trimmed)
                || $0.hostBadge.localizedCaseInsensitiveContains(trimmed)
        }
    }

    private var unresolvedNeedsYouCount: Int {
        store.needsYouItems.filter { $0.desktopOutcome == nil }.count
    }

    private func observableHandoff(for threadId: String) -> HandoffNoticeRecord? {
        if let fromMessages = store.messagesByThread[threadId]?.last(where: { $0.handoff != nil })?.handoff {
            return fromMessages
        }
        return cachedHandoffsByThread[threadId]
    }

    private func refreshCachedHandoffs() {
        var next: [String: HandoffNoticeRecord] = [:]
        for mission in store.missions {
            if let notice = store.latestHandoff(threadId: mission.rootThreadId) {
                next[mission.rootThreadId] = notice
            }
        }
        cachedHandoffsByThread = next
    }

    public var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 12) {
                HStack(spacing: 10) {
                    PinBlockMark(size: 24)
                    Text("missions.title")
                        .font(AkortTypography.largeTitle)
                        .foregroundStyle(AkortColor.ink)
                    Spacer()
                    Button {
                        isNewMissionPresented = true
                    } label: {
                        Label("missions.new", systemImage: "plus")
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.onPrimary)
                            .padding(.horizontal, 14)
                            .frame(minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    }
                    .accessibilityIdentifier("missions.new.button")
                }

                if store.confirmedRecoveryBannerCount > 0 {
                    RecoveryBannerView(store: store)
                }

                if unresolvedNeedsYouCount > 0 {
                    Button(action: onOpenNeedsYou) {
                        HStack(spacing: 10) {
                            Image(systemName: AgentState.needsYou.symbolName)
                                .foregroundStyle(AkortColor.stateNeedsYou)
                            Text(
                                String.localizedStringWithFormat(
                                    String(localized: "chat.missions.needs_you_waiting", table: "Chat"),
                                    "\(unresolvedNeedsYouCount)"
                                )
                            )
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.ink)
                            Spacer()
                            Image(systemName: "chevron.right")
                                .font(.system(size: 13, weight: .semibold))
                                .foregroundStyle(AkortColor.muted)
                        }
                        .padding(.horizontal, 14)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                                .stroke(AkortColor.cardEdge, lineWidth: 1)
                        )
                    }
                    .accessibilityIdentifier("missions.needs_you.banner")
                }

                HStack(spacing: 8) {
                    Image(systemName: "magnifyingglass")
                        .foregroundStyle(AkortColor.muted)
                    TextField("missions.search", text: $searchQuery)
                        .font(AkortTypography.editable)
                        .foregroundStyle(AkortColor.ink)
                }
                .padding(.horizontal, 12)
                .frame(minHeight: AkortMetrics.minHitTarget)
                .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                        .stroke(AkortColor.line, lineWidth: 1)
                )

                ForEach(filteredMissions) { mission in
                    let handoff = observableHandoff(for: mission.rootThreadId)
                    let hasPendingDesignGate = store.designGates.contains {
                        $0.missionId == mission.id && $0.state == .pending
                    }
                    let roi = store.missionRoiSummaries[mission.id]
                    let rootAgentId = PlanNodeResolver.agentId(forThreadId: mission.rootThreadId, in: store)

                    MissionRowCard(
                        store: store,
                        mission: mission,
                        latestHandoff: handoff,
                        hasPendingDesignGate: hasPendingDesignGate,
                        roiSummary: roi,
                        onHandoffTap: rootAgentId.map { agentId in
                            {
                                handoffSheetTarget = MissionHandoffTarget(
                                    mission: mission,
                                    agentId: agentId,
                                    handoff: handoff
                                )
                            }
                        }
                    )
                    .accessibilityIdentifier("mission.row.\(mission.id)")
                }
            }
            .padding(.horizontal, AkortMetrics.sideGutter)
            .padding(.vertical, 12)
        }
        .background(AkortColor.bg)
        .navigationBarTitleDisplayMode(.inline)
        .task(id: store.missions.map(\.id)) {
            refreshCachedHandoffs()
        }
        .sheet(isPresented: $isNewMissionPresented) {
            NewMissionSheet(isPresented: $isNewMissionPresented)
                .presentationDetents([.medium])
                .presentationBackground(AkortColor.palette)
        }
        .sheet(item: $handoffSheetTarget) { target in
            AgentHandoffControlSheet(
                store: store,
                agentId: target.agentId,
                agentTitle: target.mission.title,
                missionId: target.mission.id,
                latestHandoff: target.handoff,
                onDismiss: { handoffSheetTarget = nil }
            )
            .presentationDetents([.large])
            .presentationBackground(AkortColor.palette)
        }
    }
}

private struct MissionHandoffTarget: Identifiable {
    let mission: MissionRow
    let agentId: String
    let handoff: HandoffNoticeRecord?
    var id: String { "\(mission.id):\(agentId)" }
}

private struct MissionRowCard: View {
    @Bindable var store: AkortMobileStore
    let mission: MissionRow
    let latestHandoff: HandoffNoticeRecord?
    let hasPendingDesignGate: Bool
    let roiSummary: MissionRoiSummaryRecord?
    let onHandoffTap: (() -> Void)?

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            NavigationLink {
                ThreadView(store: store, mission: mission)
            } label: {
                VStack(alignment: .leading, spacing: 8) {
                    HStack(alignment: .firstTextBaseline) {
                        Text(mission.project)
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.accent)
                        Text("·")
                            .foregroundStyle(AkortColor.tertiary)
                        Text(mission.hostBadge)
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                        Spacer()
                        Text(mission.updatedLabel)
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.tertiary)
                    }

                    HStack {
                        Text(mission.title)
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.ink)
                            .lineLimit(1)
                        Spacer()
                        Text(
                            String.localizedStringWithFormat(
                                String(localized: "chat.missions.active_agents", table: "Chat"),
                                "\(mission.activeAgentCount)"
                            )
                        )
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    }

                    HStack(spacing: 8) {
                        AgentStateBadge(state: mission.state, overlay: mission.overlay)
                        Spacer()
                        if hasPendingDesignGate {
                            Text(String(localized: "chat.missions.design_pending_pill", table: "Chat"))
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.stateNeedsYou)
                                .padding(.horizontal, 8)
                                .padding(.vertical, 3)
                                .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                                .accessibilityIdentifier("mission.design_pending.\(mission.id)")
                        }
                        if let roiSummary, roiSummary.routingSavingsMicros > 0 {
                            let dollars = String(format: "%.2f", Double(roiSummary.routingSavingsMicros) / 1_000_000.0)
                            Text(
                                String.localizedStringWithFormat(
                                    String(localized: "chat.missions.roi_savings", table: "Chat"),
                                    dollars
                                )
                            )
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.stateRunning)
                        }
                    }
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)

            if let handoff = latestHandoff {
                HStack(spacing: 6) {
                    Image(systemName: "arrow.triangle.swap")
                        .font(.system(size: 11, weight: .semibold))
                        .foregroundStyle(AkortColor.accent)
                    Text(
                        String.localizedStringWithFormat(
                            String(localized: "chat.missions.handoff_pill", table: "Chat"),
                            handoff.fromRoute.modelKey,
                            handoff.toRoute.modelKey
                        )
                    )
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.body)
                    .lineLimit(1)
                    Spacer()
                    if let onHandoffTap {
                        Button(action: onHandoffTap) {
                            Text(String(localized: "chat.missions.handoff_action", table: "Chat"))
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.accent)
                                .padding(.horizontal, 8)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                        }
                        .accessibilityIdentifier("mission.handoff.button.\(mission.id)")
                    }
                }
                .padding(.horizontal, 8)
                .padding(.vertical, onHandoffTap == nil ? 6 : 0)
                .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .accessibilityIdentifier("mission.handoff.pill.\(mission.id)")
            }
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 10)
        .frame(minHeight: AkortMetrics.missionRowHeight, alignment: .leading)
        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                .stroke(AkortColor.cardEdge, lineWidth: 1)
        )
    }
}

private struct NewMissionSheet: View {
    @Binding var isPresented: Bool
    @State private var prompt: String = ""

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text("missions.new")
                    .font(AkortTypography.navTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Button("common.cancel") {
                    isPresented = false
                }
                .foregroundStyle(AkortColor.muted)
                .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
            }

            TextField("missions.prompt_placeholder", text: $prompt, axis: .vertical)
                .font(AkortTypography.editable)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )

            Text(String(localized: "chat.missions.create_unavailable", table: "Chat"))
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.muted)

            Spacer()

            Button {
                isPresented = false
            } label: {
                Text("missions.start")
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.muted)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
            }
            .disabled(true)
        }
        .padding(AkortMetrics.sideGutter)
        .background(AkortColor.palette)
    }
}
