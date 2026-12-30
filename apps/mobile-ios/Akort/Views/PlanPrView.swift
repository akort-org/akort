import Foundation
import SwiftUI

public enum PlanPrSection: String, CaseIterable, Identifiable, Hashable, Sendable {
    case planPr
    case editQueue

    public var id: String { rawValue }

    public var titleKey: LocalizedStringKey {
        switch self {
        case .planPr: "plan_pr.section.plan_pr"
        case .editQueue: "plan_pr.section.edit_queue"
        }
    }
}

public struct PlanPrRoute: Identifiable, Equatable, Hashable, Sendable {
    public let initialSection: PlanPrSection
    public let prId: String?

    public var id: String { "\(initialSection.rawValue):\(prId ?? "")" }

    public init(initialSection: PlanPrSection = .planPr, prId: String? = nil) {
        self.initialSection = initialSection
        self.prId = prId
    }
}

public struct PlanPrView: View {
    @Bindable public var store: AkortMobileStore
    public let focusedPrId: String?

    @State private var selectedSection: PlanPrSection
    @State private var showAllMissionsGates: Bool = false
    @State private var isNewMissionSheetPresented: Bool = false
    @State private var isAdoptLaneSheetPresented: Bool = false
    @State private var inspectedLaneTarget: PlanPrLaneTarget?
    @State private var inspectionsByNode: [String: LaneInspectionRecord] = [:]
    @State private var adoptingNodeIds: Set<String> = []
    @State private var isFlushingOutbox: Bool = false
    @State private var isTogglingMissionPause: Bool = false
    @State private var editingOutboxItem: PendingOutboxItem?
    @State private var editedOutboxBody: String = ""
    @State private var cancelOutboxTarget: PendingOutboxItem?

    public init(
        store: AkortMobileStore,
        initialSection: PlanPrSection = .planPr,
        focusedPrId: String? = nil
    ) {
        self.store = store
        self.focusedPrId = focusedPrId
        self._selectedSection = State(initialValue: initialSection)
    }

    public nonisolated static func filteredDesignGates(
        _ gates: [DesignGateRecord],
        missionId: String?,
        includeAllMissions: Bool
    ) -> [DesignGateRecord] {
        guard !includeAllMissions, let missionId, !missionId.isEmpty else {
            return gates
        }
        let matching = gates.filter { $0.missionId == nil || $0.missionId == missionId }
        return matching.isEmpty ? gates : matching
    }

    public nonisolated static func unadoptedPlanNodes(
        treeNodes: [TreeNodeRow],
        adoptions: [PlanAdoptionRecord]
    ) -> [TreeNodeRow] {
        let adoptedNodeIds = Set(adoptions.map(\.nodeId))
        return treeNodes.filter { node in
            guard let planNodeId = node.planNodeId, !planNodeId.isEmpty else { return false }
            return !adoptedNodeIds.contains(planNodeId)
        }
    }

    public nonisolated static func reviewNeedsYouItems(
        _ items: [NeedsYouItem],
        mission: MissionRow?
    ) -> [NeedsYouItem] {
        let prKinds: Set<NeedsYouKind> = [.failedCi, .approval, .decision]
        let filtered = items.filter { item in
            guard prKinds.contains(item.kind) else { return false }
            guard let mission else { return true }
            return item.mission == mission.title || item.project == mission.project
        }
        return filtered.sorted { lhs, rhs in
            if lhs.isBlocking != rhs.isBlocking { return lhs.isBlocking && !rhs.isBlocking }
            return lhs.requestId < rhs.requestId
        }
    }

    public nonisolated static func nonEmptyDrafts(_ drafts: [String: String]) -> [PlanPrDraftItem] {
        drafts.compactMap { threadId, rawBody in
            let trimmed = rawBody.trimmingCharacters(in: .whitespacesAndNewlines)
            guard !trimmed.isEmpty else { return nil }
            return PlanPrDraftItem(threadId: threadId, body: trimmed)
        }
        .sorted { $0.threadId < $1.threadId }
    }

    private var activeMission: MissionRow? {
        store.missions.first { $0.id == store.selectedMissionId } ?? store.missions.first
    }

    private var effectiveFocusedPrId: String? {
        if let focused = store.focusedPrId, !focused.isEmpty {
            return focused
        }
        if let focusedPrId, !focusedPrId.isEmpty {
            return focusedPrId
        }
        return nil
    }

    private var visibleDesignGates: [DesignGateRecord] {
        Self.filteredDesignGates(
            store.designGates,
            missionId: activeMission?.id,
            includeAllMissions: showAllMissionsGates
        )
    }

    private var unadoptedNodes: [TreeNodeRow] {
        Self.unadoptedPlanNodes(treeNodes: store.treeNodes, adoptions: store.planAdoptions)
    }

    private var reviewItems: [NeedsYouItem] {
        Self.reviewNeedsYouItems(store.needsYouItems, mission: activeMission)
    }

    private var savedDrafts: [PlanPrDraftItem] {
        Self.nonEmptyDrafts(store.draftsByThread)
    }

    private var unresolvedNeedsYouCount: Int {
        store.needsYouItems.filter { $0.desktopOutcome == nil }.count
    }

    private var hostsWithRetiredIntents: [PairedHostRecord] {
        store.pairedHosts.filter(\.hasRetiredIntents)
    }

    public var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 14) {
                if let errorMessage = store.lastBridgeError, !errorMessage.isEmpty {
                    errorBanner(message: errorMessage)
                }

                summaryHeaderBar

                sectionPicker

                if !store.missions.isEmpty {
                    missionContextStrip
                }

                switch selectedSection {
                case .planPr:
                    planAndPrContent
                case .editQueue:
                    editQueueContent
                }
            }
            .padding(.horizontal, AkortMetrics.sideGutter)
            .padding(.vertical, 12)
        }
        .background(AkortColor.bg)
        .navigationTitle("plan_pr.title")
        .navigationBarTitleDisplayMode(.inline)
        .accessibilityIdentifier("plan_pr.screen")
        .task(id: activeMission?.id) {
            if let missionId = activeMission?.id, store.treeNodes.isEmpty {
                await store.selectMission(missionId)
            }
        }
        .sheet(isPresented: $isNewMissionSheetPresented) {
            NewMissionWorkflowSheet(store: store) {
                isNewMissionSheetPresented = false
            }
            .presentationDetents([.medium, .large])
            .presentationBackground(AkortColor.palette)
        }
        .sheet(isPresented: $isAdoptLaneSheetPresented) {
            AdoptLaneSheet(store: store) {
                isAdoptLaneSheetPresented = false
            }
            .presentationDetents([.medium])
            .presentationBackground(AkortColor.palette)
        }
        .sheet(item: $inspectedLaneTarget) { target in
            LaneInspectionSheet(
                store: store,
                planNodeId: target.planNodeId,
                agentId: target.agentId,
                nodeTitle: target.nodeTitle,
                onDismiss: { inspectedLaneTarget = nil }
            )
            .presentationDetents([.medium, .large])
            .presentationBackground(AkortColor.palette)
        }
        .sheet(item: $editingOutboxItem) { item in
            outboxEditSheet(for: item)
        }
        .confirmationDialog(
            String(localized: "plan_pr.queue.cancel_confirm_title"),
            isPresented: Binding(
                get: { cancelOutboxTarget != nil },
                set: { if !$0 { cancelOutboxTarget = nil } }
            ),
            presenting: cancelOutboxTarget
        ) { item in
            Button("plan_pr.queue.cancel_confirm_action", role: .destructive) {
                let reqId = item.clientRequestId
                cancelOutboxTarget = nil
                Task { await store.cancelOutboxEntry(clientRequestId: reqId) }
            }
            Button("common.cancel", role: .cancel) {
                cancelOutboxTarget = nil
            }
        } message: { item in
            Text(
                String.localizedStringWithFormat(
                    String(localized: "plan_pr.queue.cancel_confirm_message"),
                    item.environmentId
                )
            )
        }
    }

    private func errorBanner(message: String) -> some View {
        HStack(spacing: 8) {
            Image(systemName: "exclamationmark.triangle.fill")
                .foregroundStyle(AkortColor.stateFailed)
            Text(message)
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
            .accessibilityLabel(String(localized: "plan_pr.error.dismiss"))
        }
        .padding(12)
        .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
        .accessibilityIdentifier("plan_pr.error.banner")
    }

    private var summaryHeaderBar: some View {
        HStack(spacing: 10) {
            VStack(alignment: .leading, spacing: 2) {
                Text(String(localized: "missions.count", defaultValue: "\(store.missions.count) missions"))
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                if unresolvedNeedsYouCount > 0 {
                    Text(String(localized: "needs_you.pending.count", defaultValue: "\(unresolvedNeedsYouCount) approvals waiting"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.stateNeedsYou)
                } else {
                    Text(String(localized: "plan_pr.queue.count", defaultValue: "\(store.pendingOutbox.count) queued messages"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                }
            }
            Spacer()
            Button {
                isNewMissionSheetPresented = true
            } label: {
                Label("missions.new", systemImage: "plus")
                    .font(AkortTypography.badge)
                    .foregroundStyle(selectedSection == .planPr ? AkortColor.onPrimary : AkortColor.ink)
                    .padding(.horizontal, 12)
                    .frame(minHeight: AkortMetrics.minHitTarget)
                    .background(
                        selectedSection == .planPr ? AkortColor.primary : AkortColor.tray,
                        in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                    )
            }
            .accessibilityIdentifier("plan_pr.new_mission.button")
        }
    }

    private var sectionPicker: some View {
        HStack(spacing: 8) {
            ForEach(PlanPrSection.allCases) { section in
                let isSelected = selectedSection == section
                Button {
                    selectedSection = section
                } label: {
                    HStack(spacing: 6) {
                        Text(section.titleKey)
                            .font(AkortTypography.sectionTitle)
                        if section == .editQueue && !store.pendingOutbox.isEmpty {
                            Text("\(store.pendingOutbox.count)")
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.reconnect)
                                .padding(.horizontal, 6)
                                .padding(.vertical, 2)
                                .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                        }
                    }
                    .foregroundStyle(isSelected ? AkortColor.ink : AkortColor.muted)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.segmentedFilterHeight)
                    .background(
                        isSelected ? AkortColor.raised : AkortColor.panel,
                        in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                    )
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(isSelected ? AkortColor.focus : AkortColor.cardEdge, lineWidth: 1)
                    )
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("plan_pr.section.\(section.rawValue)")
            }
        }
    }

    private var missionContextStrip: some View {
        VStack(alignment: .leading, spacing: 8) {
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    ForEach(store.missions) { mission in
                        let isSelected = activeMission?.id == mission.id
                        Button {
                            Task { await store.selectMission(mission.id) }
                        } label: {
                            HStack(spacing: 6) {
                                Text(mission.project.isEmpty ? mission.title : "\(mission.project) · \(mission.title)")
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(isSelected ? AkortColor.ink : AkortColor.muted)
                                    .lineLimit(1)
                            }
                            .padding(.horizontal, 10)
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
                        .accessibilityIdentifier("plan_pr.mission.\(mission.id)")
                    }
                }
            }

            if let mission = activeMission {
                HStack(spacing: 8) {
                    AgentStateBadge(state: mission.state, overlay: mission.overlay)
                    if !mission.hostBadge.isEmpty {
                        Text(mission.hostBadge)
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                    }
                    Spacer()
                    Button {
                        Task {
                            isTogglingMissionPause = true
                            if mission.isPausedOrPausing {
                                _ = await store.resumeMission(missionId: mission.id)
                            } else {
                                _ = await store.pauseMission(missionId: mission.id)
                            }
                            isTogglingMissionPause = false
                        }
                    } label: {
                        Text(LocalizedStringKey(mission.isPausedOrPausing ? "thread.mission.resume" : "thread.mission.pause"))
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.ink)
                            .padding(.horizontal, 10)
                            .frame(minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    }
                    .disabled(store.isEnvironmentDisconnected || isTogglingMissionPause)
                    .accessibilityIdentifier("plan_pr.mission.pause_toggle.\(mission.id)")
                }
                .padding(10)
                .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                        .stroke(AkortColor.cardEdge, lineWidth: 1)
                )
            }
        }
    }

    @ViewBuilder
    private var planAndPrContent: some View {
        if let prId = effectiveFocusedPrId {
            HStack(spacing: 10) {
                Image(systemName: "arrow.triangle.pull")
                    .foregroundStyle(AkortColor.accent)
                VStack(alignment: .leading, spacing: 2) {
                    Text("plan_pr.focused_pr.title")
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                    Text(
                        String.localizedStringWithFormat(
                            String(localized: "deep_link.pr_banner"),
                            prId
                        )
                    )
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                }
                Spacer()
                Button("deep_link.doc_close") {
                    store.focusedPrId = nil
                }
                .font(AkortTypography.badge)
                .foregroundStyle(AkortColor.muted)
                .frame(minHeight: AkortMetrics.minHitTarget)
            }
            .padding(12)
            .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                    .stroke(AkortColor.accent, lineWidth: 1)
            )
            .accessibilityIdentifier("plan_pr.focused_pr.card")
        }

        planAdoptionsSection

        designGatesSection

        prChecksAndRoiSection
    }

    private var planAdoptionsSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("plan_pr.adoptions.title")
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Text(String(localized: "plan_pr.adoptions.count", defaultValue: "\(store.planAdoptions.count) adopted lanes"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                }
                Spacer()
                Button {
                    isAdoptLaneSheetPresented = true
                } label: {
                    Text("plan_pr.adoptions.adopt_action")
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 10)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                .disabled(store.isEnvironmentDisconnected)
                .accessibilityIdentifier("plan_pr.adopt_lane.open")
            }

            if !unadoptedNodes.isEmpty {
                VStack(alignment: .leading, spacing: 8) {
                    Text("plan_pr.adoptions.unadopted_title")
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)

                    ForEach(unadoptedNodes) { node in
                        if let planNodeId = node.planNodeId {
                            HStack(spacing: 8) {
                                VStack(alignment: .leading, spacing: 2) {
                                    Text(node.title)
                                        .font(AkortTypography.sectionTitle)
                                        .foregroundStyle(AkortColor.ink)
                                    Text("\(planNodeId) · \(node.roleLabel)")
                                        .font(AkortTypography.mono)
                                        .foregroundStyle(AkortColor.muted)
                                }
                                Spacer()
                                Button {
                                    Task {
                                        adoptingNodeIds.insert(planNodeId)
                                        await store.adoptAgent(nodeId: planNodeId, agentId: node.id)
                                        adoptingNodeIds.remove(planNodeId)
                                    }
                                } label: {
                                    Text("plan_pr.adoptions.adopt_now")
                                        .font(AkortTypography.badge)
                                        .foregroundStyle(AkortColor.accent)
                                        .padding(.horizontal, 10)
                                        .frame(minHeight: AkortMetrics.minHitTarget)
                                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                }
                                .disabled(store.isEnvironmentDisconnected || adoptingNodeIds.contains(planNodeId))
                                .accessibilityIdentifier("plan_pr.adopt.\(planNodeId)")
                            }
                            .padding(12)
                            .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        }
                    }
                }
            }

            if store.planAdoptions.isEmpty && unadoptedNodes.isEmpty {
                Text("plan_pr.adoptions.empty")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .accessibilityIdentifier("plan_pr.adoptions.empty")
            } else {
                ForEach(store.planAdoptions, id: \.planAdoptionKey) { adoption in
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(adoption.nodeId)
                                    .font(AkortTypography.sectionTitle)
                                    .foregroundStyle(AkortColor.ink)
                                Text(adoption.agentId)
                                    .font(AkortTypography.mono)
                                    .foregroundStyle(AkortColor.muted)
                            }
                            Spacer()
                            Text(String(adoption.adoptedAtSha.prefix(8)))
                                .font(AkortTypography.mono)
                                .foregroundStyle(AkortColor.accent)
                        }

                        if let adoptedAtMs = adoption.adoptedAtMs {
                            Text(InboxFormat.formatTimestampMs(adoptedAtMs))
                                .font(AkortTypography.metadata)
                                .foregroundStyle(AkortColor.tertiary)
                        }

                        if let inspection = inspectionsByNode[adoption.nodeId] {
                            VStack(alignment: .leading, spacing: 4) {
                                Text(
                                    String.localizedStringWithFormat(
                                        String(localized: "plan_pr.adoptions.inspection_metrics"),
                                        inspection.verdict ?? String(localized: "plan_pr.adoptions.verdict_pending"),
                                        Int64(inspection.reviewRounds),
                                        Int64(inspection.blockingOpenCount),
                                        Int64(inspection.untriagedCount)
                                    )
                                )
                                .font(AkortTypography.metadata)
                                .foregroundStyle(inspection.blockingOpenCount > 0 ? AkortColor.stateFailed : AkortColor.body)
                                if let reviewedSha = inspection.reviewedSha, !reviewedSha.isEmpty {
                                    Text(reviewedSha)
                                        .font(AkortTypography.mono)
                                        .foregroundStyle(AkortColor.tertiary)
                                }
                            }
                            .padding(8)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        }

                        HStack(spacing: 8) {
                            Button {
                                Task {
                                    if let inspection = await store.inspectLane(nodeId: adoption.nodeId) {
                                        inspectionsByNode[adoption.nodeId] = inspection
                                    }
                                }
                            } label: {
                                Text("plan_pr.adoptions.inspect")
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.ink)
                                    .padding(.horizontal, 10)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                            .accessibilityIdentifier("plan_pr.inspect.\(adoption.nodeId)")

                            Button {
                                let nodeTitle = store.treeNodes.first(where: { $0.id == adoption.agentId || $0.planNodeId == adoption.nodeId })?.title
                                    ?? adoption.nodeId
                                inspectedLaneTarget = PlanPrLaneTarget(
                                    planNodeId: adoption.nodeId,
                                    agentId: adoption.agentId,
                                    nodeTitle: nodeTitle
                                )
                            } label: {
                                Text("plan_pr.adoptions.open_sheet")
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.accent)
                                    .padding(.horizontal, 10)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                            .accessibilityIdentifier("plan_pr.lane_sheet.\(adoption.nodeId)")
                        }
                    }
                    .padding(14)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(AkortColor.cardEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("plan_pr.adoption.\(adoption.nodeId)")
                }
            }
        }
        .accessibilityIdentifier("plan_pr.adoptions.section")
    }

    private var designGatesSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("plan_pr.gates.title")
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Text(String(localized: "plan_pr.gates.count", defaultValue: "\(visibleDesignGates.count) design gates"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                }
                Spacer()
                if store.missions.count > 1 {
                    Button {
                        showAllMissionsGates.toggle()
                    } label: {
                        Text(LocalizedStringKey(showAllMissionsGates ? "plan_pr.gates.scope_active" : "plan_pr.gates.scope_all"))
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.accent)
                            .padding(.horizontal, 10)
                            .frame(minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    }
                    .accessibilityIdentifier("plan_pr.gates.scope_toggle")
                }
            }

            if visibleDesignGates.isEmpty {
                Text("plan_pr.gates.empty")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .accessibilityIdentifier("plan_pr.gates.empty")
            } else {
                ForEach(visibleDesignGates) { gate in
                    DesignPreviewCardView(store: store, gate: gate)
                }
            }
        }
        .accessibilityIdentifier("plan_pr.gates.section")
    }

    private var prChecksAndRoiSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("plan_pr.checks.title")
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Text(String(localized: "plan_pr.checks.count", defaultValue: "\(reviewItems.count) review items"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                }
                Spacer()
                if let missionId = activeMission?.id {
                    Button {
                        Task { await store.refreshMissionRoi(missionId: missionId) }
                    } label: {
                        Image(systemName: "arrow.clockwise")
                            .foregroundStyle(AkortColor.muted)
                            .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                    }
                    .accessibilityLabel(String(localized: "plan_pr.checks.refresh_roi"))
                    .accessibilityIdentifier("plan_pr.roi.refresh")
                }
            }

            if let missionId = activeMission?.id, let roi = store.missionRoiSummaries[missionId] {
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text("plan_pr.roi.summary_title")
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.muted)
                        Spacer()
                        Text(InboxFormat.formatSignedMicros(roi.routingSavingsMicros))
                            .font(AkortTypography.badge)
                            .foregroundStyle(roi.routingSavingsMicros >= 0 ? AkortColor.stateRunning : AkortColor.reconnect)
                    }

                    Text(
                        String.localizedStringWithFormat(
                            String(localized: "plan_pr.roi.metrics_line"),
                            InboxFormat.formatMicros(roi.observedCostMicros),
                            Int64(roi.specCatches),
                            Int64(roi.fileLockConflictsPrevented)
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.body)

                    if let deltaPct = roi.pairedDeltaReviewSavingsPct {
                        Text(
                            String.localizedStringWithFormat(
                                String(localized: "plan_pr.roi.delta_savings"),
                                InboxFormat.formatPercentDouble(deltaPct)
                            )
                        )
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.accent)
                    }
                }
                .padding(12)
                .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                        .stroke(AkortColor.cardEdge, lineWidth: 1)
                )
                .accessibilityIdentifier("plan_pr.roi.card")
            }

            if reviewItems.isEmpty {
                Text("plan_pr.checks.empty")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .accessibilityIdentifier("plan_pr.checks.empty")
            } else {
                ForEach(reviewItems) { item in
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Text(item.title)
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                            Spacer()
                            Text(InboxFormat.localizedKind(item.kind))
                                .font(AkortTypography.badge)
                                .foregroundStyle(item.kind == .failedCi ? AkortColor.stateFailed : AkortColor.stateNeedsYou)
                        }
                        Text("\(item.machine) · \(item.ageLabel)")
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.tertiary)
                        Text(item.evidenceSummary)
                            .font(AkortTypography.body)
                            .foregroundStyle(AkortColor.body)
                        if let outcome = item.desktopOutcome {
                            Text(outcome)
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.stateDone)
                        }
                    }
                    .padding(12)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(AkortColor.cardEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("plan_pr.check.\(item.requestId)")
                }
            }
        }
        .accessibilityIdentifier("plan_pr.checks.section")
    }

    @ViewBuilder
    private var editQueueContent: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 8) {
                Image(systemName: store.isEnvironmentDisconnected ? "wifi.slash" : "tray.full")
                    .foregroundStyle(store.isEnvironmentDisconnected ? AkortColor.reconnect : AkortColor.stateRunning)
                VStack(alignment: .leading, spacing: 2) {
                    Text("plan_pr.queue.title")
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Text(String(localized: "plan_pr.queue.count", defaultValue: "\(store.pendingOutbox.count) queued messages"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(store.pendingOutbox.isEmpty ? AkortColor.muted : AkortColor.reconnect)
                }
                Spacer()
                Button {
                    Task {
                        isFlushingOutbox = true
                        store.lastBridgeError = nil
                        await store.flushOutbox()
                        isFlushingOutbox = false
                    }
                } label: {
                    Text(LocalizedStringKey(isFlushingOutbox ? "plan_pr.queue.flushing" : "plan_pr.queue.flush"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(
                            (!store.isEnvironmentDisconnected && !store.pendingOutbox.isEmpty && !isFlushingOutbox)
                                ? AkortColor.onPrimary
                                : AkortColor.muted
                        )
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(
                            (!store.isEnvironmentDisconnected && !store.pendingOutbox.isEmpty && !isFlushingOutbox)
                                ? AkortColor.primary
                                : AkortColor.tray,
                            in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                        )
                }
                .disabled(store.isEnvironmentDisconnected || store.pendingOutbox.isEmpty || isFlushingOutbox)
                .accessibilityIdentifier("plan_pr.queue.flush")
            }

            if store.isEnvironmentDisconnected {
                Text("plan_pr.queue.offline_hint")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.reconnect)
            }

            if store.pendingOutbox.isEmpty {
                Text("plan_pr.queue.empty")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .accessibilityIdentifier("plan_pr.queue.empty")
            } else {
                ForEach(store.pendingOutbox) { item in
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Text("\(item.environmentId) · \(item.deviceId)")
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.accent)
                            Spacer()
                            Text(item.createdAtLabel)
                                .font(AkortTypography.metadata)
                                .foregroundStyle(AkortColor.tertiary)
                        }

                        Text(item.threadId)
                            .font(AkortTypography.mono)
                            .foregroundStyle(AkortColor.muted)

                        Text(item.body)
                            .textSelection(.enabled)
                            .font(AkortTypography.body)
                            .foregroundStyle(AkortColor.ink)

                        if let code = item.refusedCode {
                            RefusedOutboxNotice(code: code)
                        }
                        if let error = item.sendError {
                            OutboxSendErrorNotice(error: error)
                        }
                        HStack(spacing: 8) {
                            if item.refusedCode == nil {
                                Button {
                                    editedOutboxBody = item.body
                                    editingOutboxItem = item
                                } label: {
                                    Text("plan_pr.queue.edit")
                                        .font(AkortTypography.badge)
                                        .foregroundStyle(AkortColor.ink)
                                        .padding(.horizontal, 12)
                                        .frame(minHeight: AkortMetrics.minHitTarget)
                                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                }
                                .accessibilityIdentifier("plan_pr.queue.edit.\(item.clientRequestId)")
                            }

                            Button {
                                cancelOutboxTarget = item
                            } label: {
                                Text("plan_pr.queue.cancel_item")
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.danger)
                                    .padding(.horizontal, 12)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                            .accessibilityIdentifier("plan_pr.queue.cancel.\(item.clientRequestId)")
                        }
                    }
                    .padding(12)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(AkortColor.cardEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("plan_pr.queue.item.\(item.clientRequestId)")
                }
            }

            if !savedDrafts.isEmpty {
                VStack(alignment: .leading, spacing: 8) {
                    Text("plan_pr.drafts.title")
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Text(String(localized: "plan_pr.drafts.count", defaultValue: "\(savedDrafts.count) saved drafts"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)

                    ForEach(savedDrafts) { draft in
                        let token = store.composerDraft(threadId: draft.threadId).token
                        VStack(alignment: .leading, spacing: 8) {
                            Text(draft.threadId)
                                .font(AkortTypography.mono)
                                .foregroundStyle(AkortColor.accent)
                            Text(draft.body)
                                .font(AkortTypography.body)
                                .foregroundStyle(AkortColor.ink)
                            HStack(spacing: 8) {
                                Button {
                                    guard let claim = store.claimDraft(token, text: draft.body) else { return }
                                    store.startQueueing(claim)
                                } label: {
                                    Text(LocalizedStringKey(store.isEnvironmentDisconnected ? "composer.queue_offline" : "composer.queue"))
                                        .font(AkortTypography.badge)
                                        .foregroundStyle(AkortColor.ink)
                                        .padding(.horizontal, 12)
                                        .frame(minHeight: AkortMetrics.minHitTarget)
                                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                }
                                .accessibilityIdentifier("plan_pr.draft.queue.\(draft.threadId)")

                                Button {
                                    store.discardDraft(token)
                                } label: {
                                    Text("plan_pr.drafts.discard")
                                        .font(AkortTypography.badge)
                                        .foregroundStyle(AkortColor.danger)
                                        .padding(.horizontal, 12)
                                        .frame(minHeight: AkortMetrics.minHitTarget)
                                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                }
                                .accessibilityIdentifier("plan_pr.draft.discard.\(draft.threadId)")
                            }
                        }
                        .padding(12)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                                .stroke(AkortColor.cardEdge, lineWidth: 1)
                        )
                        .accessibilityIdentifier("plan_pr.draft.\(draft.threadId)")
                    }
                }
            }

            ForEach(hostsWithRetiredIntents) { host in
                VStack(alignment: .leading, spacing: 6) {
                    Text(
                        host.retiredIntentsUnreadable
                            ? InboxFormat.retiredIntentsSummary(host)
                            : String.localizedStringWithFormat(
                                String(localized: "plan_pr.queue.retired_summary"),
                                host.envId,
                                Int64(host.retiredIntentCount)
                            )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.reconnect)
                    RetiredIntentsDiscardControl(
                        store: store,
                        envId: host.envId,
                        buttonIdentifier: "plan_pr.queue.retired_discard.\(host.envId)"
                    )
                }
                .padding(12)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .accessibilityIdentifier("plan_pr.queue.retired.\(host.envId)")
            }
        }
        .accessibilityIdentifier("plan_pr.queue.section")
    }

    private func outboxEditSheet(for item: PendingOutboxItem) -> some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("plan_pr.queue.edit_sheet_title")
                .font(AkortTypography.navTitle)
                .foregroundStyle(AkortColor.ink)
            Text("\(item.environmentId) · \(item.threadId)")
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.muted)

            TextField("plan_pr.queue.edit_placeholder", text: $editedOutboxBody, axis: .vertical)
                .font(AkortTypography.editable)
                .foregroundStyle(AkortColor.ink)
                .lineLimit(2...5)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )
                .accessibilityIdentifier("plan_pr.queue.edit_input")

            HStack(spacing: 10) {
                Button("common.cancel") {
                    editingOutboxItem = nil
                }
                .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                .foregroundStyle(AkortColor.ink)

                Button("common.save") {
                    let nextBody = editedOutboxBody.trimmingCharacters(in: .whitespacesAndNewlines)
                    let reqId = item.clientRequestId
                    editingOutboxItem = nil
                    Task {
                        await store.editOutboxEntry(clientRequestId: reqId, newBody: nextBody)
                    }
                }
                .disabled(editedOutboxBody.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                .foregroundStyle(AkortColor.onPrimary)
                .accessibilityIdentifier("plan_pr.queue.edit_save")
            }
            Spacer()
        }
        .padding(AkortMetrics.sideGutter)
        .background(AkortColor.palette)
        .presentationDetents([.medium])
    }
}

public struct PlanPrDraftItem: Equatable, Identifiable, Sendable {
    public let threadId: String
    public let body: String
    public var id: String { threadId }

    public init(threadId: String, body: String) {
        self.threadId = threadId
        self.body = body
    }
}

private struct PlanPrLaneTarget: Identifiable {
    let planNodeId: String
    let agentId: String
    let nodeTitle: String
    var id: String { "\(planNodeId):\(agentId)" }
}

private extension PlanAdoptionRecord {
    var planAdoptionKey: String { "\(nodeId):\(agentId)" }
}

private struct NewMissionWorkflowSheet: View {
    @Bindable var store: AkortMobileStore
    let onDismiss: () -> Void

    @State private var selectedMissionId: String = ""
    @State private var objectivePrompt: String = ""
    @State private var isSubmitting: Bool = false

    private var targetMission: MissionRow? {
        store.missions.first(where: { $0.id == selectedMissionId })
            ?? store.missions.first(where: { $0.id == store.selectedMissionId })
            ?? store.missions.first
    }

    private var trimmedPrompt: String {
        objectivePrompt.trimmingCharacters(in: .whitespacesAndNewlines)
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                HStack {
                    Text("plan_pr.new_mission.title")
                        .font(AkortTypography.navTitle)
                        .foregroundStyle(AkortColor.ink)
                    Spacer()
                    Button("common.cancel", action: onDismiss)
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }

                Text("plan_pr.new_mission.scope_note")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)

                if !store.pairedHosts.isEmpty {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("plan_pr.new_mission.host_label")
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.muted)
                        ScrollView(.horizontal, showsIndicators: false) {
                            HStack(spacing: 8) {
                                ForEach(store.pairedHosts) { host in
                                    Button {
                                        Task { await store.selectHost(envId: host.envId) }
                                    } label: {
                                        Text(host.envId)
                                            .font(AkortTypography.mono)
                                            .foregroundStyle(AkortColor.ink)
                                            .padding(.horizontal, 10)
                                            .frame(minHeight: AkortMetrics.minHitTarget)
                                            .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                    }
                                    .buttonStyle(.plain)
                                    .accessibilityIdentifier("plan_pr.new_mission.host.\(host.envId)")
                                }
                            }
                        }
                    }
                }

                if store.missions.isEmpty {
                    VStack(alignment: .leading, spacing: 10) {
                        Text("plan_pr.new_mission.no_missions")
                            .font(AkortTypography.body)
                            .foregroundStyle(AkortColor.body)
                        Button {
                            Task { await store.bootstrap() }
                        } label: {
                            Text("plan_pr.new_mission.refresh")
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.onPrimary)
                                .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                                .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        }
                        .accessibilityIdentifier("plan_pr.new_mission.refresh")
                    }
                    .padding(12)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                } else {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("plan_pr.new_mission.target_label")
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.muted)
                        ForEach(store.missions) { mission in
                            let isSelected = targetMission?.id == mission.id
                            Button {
                                selectedMissionId = mission.id
                            } label: {
                                HStack {
                                    VStack(alignment: .leading, spacing: 2) {
                                        Text(mission.title)
                                            .font(AkortTypography.sectionTitle)
                                            .foregroundStyle(AkortColor.ink)
                                        Text("\(mission.project) · \(mission.hostBadge)")
                                            .font(AkortTypography.metadata)
                                            .foregroundStyle(AkortColor.muted)
                                    }
                                    Spacer()
                                    Image(systemName: isSelected ? "largecircle.fill.circle" : "circle")
                                        .foregroundStyle(isSelected ? AkortColor.primary : AkortColor.muted)
                                }
                                .padding(10)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                                .background(
                                    isSelected ? AkortColor.raised : AkortColor.panel,
                                    in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                                )
                            }
                            .buttonStyle(.plain)
                            .accessibilityIdentifier("plan_pr.new_mission.target.\(mission.id)")
                        }
                    }

                    TextField("missions.prompt_placeholder", text: $objectivePrompt, axis: .vertical)
                        .font(AkortTypography.editable)
                        .foregroundStyle(AkortColor.ink)
                        .lineLimit(3...6)
                        .padding(12)
                        .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                                .stroke(AkortColor.inputEdge, lineWidth: 1)
                        )
                        .accessibilityIdentifier("plan_pr.new_mission.prompt")

                    let token = targetMission.map { store.composerDraft(threadId: $0.rootThreadId).token }
                    Button {
                        guard !isSubmitting, let mission = targetMission, let token, token.threadId == mission.rootThreadId,
                              let claim = store.claimDraft(token, text: trimmedPrompt) else { return }
                        isSubmitting = true
                        Task {
                            await store.selectMission(mission.id)
                            let isTaken = await store.sendDraft(claim)
                            isSubmitting = false
                            if isTaken {
                                objectivePrompt = ""
                                onDismiss()
                            }
                        }
                    } label: {
                        Text(LocalizedStringKey(store.isEnvironmentDisconnected ? "composer.queue_offline" : "plan_pr.new_mission.dispatch"))
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.onPrimary)
                            .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    }
                    .disabled(targetMission == nil || trimmedPrompt.isEmpty || isSubmitting)
                    .accessibilityIdentifier("plan_pr.new_mission.submit")
                }
            }
            .padding(AkortMetrics.sideGutter)
        }
        .background(AkortColor.palette)
        .onAppear {
            selectedMissionId = store.selectedMissionId ?? store.missions.first?.id ?? ""
        }
    }
}

private struct AdoptLaneSheet: View {
    @Bindable var store: AkortMobileStore
    let onDismiss: () -> Void

    @State private var nodeId: String = ""
    @State private var agentId: String = ""
    @State private var isSubmitting: Bool = false

    private var canSubmit: Bool {
        !nodeId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !agentId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !store.isEnvironmentDisconnected
            && !isSubmitting
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack {
                Text("plan_pr.adopt_sheet.title")
                    .font(AkortTypography.navTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Button("common.cancel", action: onDismiss)
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.muted)
                    .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
            }

            if !store.treeNodes.isEmpty {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        ForEach(store.treeNodes) { node in
                            Button {
                                agentId = node.id
                                nodeId = node.planNodeId ?? node.id
                            } label: {
                                Text(node.title)
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.ink)
                                    .padding(.horizontal, 10)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            }

            TextField("plan_pr.adopt_sheet.node_placeholder", text: $nodeId)
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )
                .accessibilityIdentifier("plan_pr.adopt_sheet.node_input")

            TextField("plan_pr.adopt_sheet.agent_placeholder", text: $agentId)
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )
                .accessibilityIdentifier("plan_pr.adopt_sheet.agent_input")

            Button {
                let targetNode = nodeId.trimmingCharacters(in: .whitespacesAndNewlines)
                let targetAgent = agentId.trimmingCharacters(in: .whitespacesAndNewlines)
                Task {
                    isSubmitting = true
                    await store.adoptAgent(nodeId: targetNode, agentId: targetAgent)
                    isSubmitting = false
                    onDismiss()
                }
            } label: {
                Text("plan_pr.adoptions.adopt_now")
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.onPrimary)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
            }
            .disabled(!canSubmit)
            .accessibilityIdentifier("plan_pr.adopt_sheet.submit")

            Spacer()
        }
        .padding(AkortMetrics.sideGutter)
        .background(AkortColor.palette)
    }
}
