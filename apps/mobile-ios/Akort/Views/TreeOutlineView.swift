import Foundation
import SwiftUI

public struct TreeOutlineView: View {
    @Bindable public var store: AkortMobileStore

    @State private var selectedNode: TreeNodeRow?
    @State private var breadcrumbAnchorId: String?
    @State private var expandedFoldedIds: Set<String> = []
    @State private var openedThreadDestination: TreeThreadDestination?
    @State private var inspectedLaneTarget: TreeLaneInspectionTarget?
    @State private var handoffSheetNode: TreeNodeRow?
    @State private var cachedHandoffsByThread: [String: HandoffNoticeRecord] = [:]

    public init(store: AkortMobileStore) {
        self.store = store
    }

    private var activeMission: MissionRow? {
        store.missions.first { $0.id == store.selectedMissionId } ?? store.missions.first
    }

    private func observableHandoff(for threadId: String) -> HandoffNoticeRecord? {
        if let fromMessages = store.messagesByThread[threadId]?.last(where: { $0.handoff != nil })?.handoff {
            return fromMessages
        }
        return cachedHandoffsByThread[threadId]
    }

    private func refreshCachedHandoffs() {
        var next: [String: HandoffNoticeRecord] = [:]
        var threadIds = Set(store.treeNodes.map(\.threadId))
        if let rootThreadId = activeMission?.rootThreadId {
            threadIds.insert(rootThreadId)
        }
        for threadId in threadIds {
            if let notice = store.latestHandoff(threadId: threadId) {
                next[threadId] = notice
            }
        }
        cachedHandoffsByThread = next
    }

    private var activeMissionHandoff: HandoffNoticeRecord? {
        guard let rootThreadId = activeMission?.rootThreadId else { return nil }
        return observableHandoff(for: rootThreadId)
    }

    private var baseDepth: Int {
        guard let anchorId = breadcrumbAnchorId,
              let anchor = store.treeNodes.first(where: { $0.id == anchorId }) else {
            return 0
        }
        return anchor.depth
    }

    private var breadcrumbNodes: [TreeNodeRow] {
        guard let anchorId = breadcrumbAnchorId else { return [] }
        return store.treeNodes.filter { $0.id == anchorId || $0.depth < baseDepth }
    }

    public var body: some View {
        ZStack(alignment: .bottom) {
            VStack(alignment: .leading, spacing: 0) {
                if !store.missions.isEmpty {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 8) {
                            Text(String(localized: "chat.tree.mission_picker", table: "Chat"))
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.muted)
                            ForEach(store.missions) { mission in
                                let isCurrent = activeMission?.id == mission.id
                                Button {
                                    selectedNode = nil
                                    breadcrumbAnchorId = nil
                                    expandedFoldedIds.removeAll()
                                    Task { await store.selectMission(mission.id) }
                                } label: {
                                    Text("\(mission.project) · \(mission.title)")
                                        .font(AkortTypography.badge)
                                        .foregroundStyle(isCurrent ? AkortColor.ink : AkortColor.muted)
                                        .lineLimit(1)
                                        .padding(.horizontal, 10)
                                        .frame(minHeight: AkortMetrics.minHitTarget)
                                        .background(
                                            isCurrent ? AkortColor.raised : AkortColor.panel,
                                            in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                                        )
                                        .overlay(
                                            RoundedRectangle(cornerRadius: 10, style: .continuous)
                                                .stroke(isCurrent ? AkortColor.focus : AkortColor.cardEdge, lineWidth: 1)
                                        )
                                }
                                .buttonStyle(.plain)
                                .accessibilityIdentifier("tree.mission.\(mission.id)")
                            }
                        }
                        .padding(.horizontal, AkortMetrics.sideGutter)
                        .padding(.vertical, 6)
                    }
                    .background(AkortColor.nav)
                }

                if !breadcrumbNodes.isEmpty {
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 6) {
                            Button("tree.root") {
                                breadcrumbAnchorId = nil
                            }
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.accent)
                            .frame(minHeight: AkortMetrics.minHitTarget)

                            ForEach(breadcrumbNodes) { crumb in
                                Text("/")
                                    .foregroundStyle(AkortColor.tertiary)
                                Button(crumb.title) {
                                    breadcrumbAnchorId = crumb.id
                                }
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.ink)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                            }
                        }
                        .padding(.horizontal, AkortMetrics.sideGutter)
                    }
                    .background(AkortColor.nav)
                    .accessibilityIdentifier("tree.breadcrumb")
                }

                ScrollView {
                    LazyVStack(spacing: 6) {
                        if let handoff = activeMissionHandoff {
                            ContextHandoffNoticeView(notice: handoff, compact: true)
                                .accessibilityIdentifier("tree.mission.handoff")
                        }

                        ForEach(store.treeNodes) { node in
                            let relativeDepth = max(0, node.depth - baseDepth)
                            let clampedDepth = min(relativeDepth, AkortMetrics.treeMaxVisibleDepth)
                            let isSelected = selectedNode?.id == node.id
                            let resolvedPlanNodeId = PlanNodeResolver.planNodeId(forAgentId: node.id, in: store)
                            let nodeGate = resolvedPlanNodeId.flatMap { planId in
                                store.designGates.first { $0.nodeId == planId }
                            }
                            let nodeAdoption = store.planAdoptions.first { $0.agentId == node.id }
                            let routeBadgeText = routeBadge(for: node)
                            let isFoldedExpanded = expandedFoldedIds.contains(node.id)

                            VStack(alignment: .leading, spacing: 4) {
                                HStack(spacing: 10) {
                                    Button {
                                        selectedNode = node
                                        store.selectedNodeId = resolvedPlanNodeId
                                        if relativeDepth >= AkortMetrics.treeMaxVisibleDepth {
                                            breadcrumbAnchorId = node.parentId ?? node.id
                                        }
                                    } label: {
                                        VStack(alignment: .leading, spacing: 4) {
                                            HStack(spacing: 6) {
                                                Text(node.title)
                                                    .font(AkortTypography.sectionTitle)
                                                    .foregroundStyle(AkortColor.ink)
                                                Text(node.roleLabel)
                                                    .font(AkortTypography.badge)
                                                    .foregroundStyle(AkortColor.muted)
                                                if let routeBadgeText {
                                                    Text(routeBadgeText)
                                                        .font(AkortTypography.badge)
                                                        .foregroundStyle(AkortColor.accent)
                                                        .lineLimit(1)
                                                }
                                            }
                                            HStack(spacing: 8) {
                                                AgentStateBadge(state: node.state, overlay: node.overlay)
                                                if node.hasBlockingDescendant {
                                                    Text(String(localized: "chat.tree.blocking_badge", table: "Chat"))
                                                        .font(AkortTypography.badge)
                                                        .foregroundStyle(AkortColor.stateNeedsYou)
                                                }
                                                if let gate = nodeGate {
                                                    Text(
                                                        String.localizedStringWithFormat(
                                                            String(localized: "chat.tree.design_gate_pill", table: "Chat"),
                                                            designStateShortLabel(gate.state)
                                                        )
                                                    )
                                                    .font(AkortTypography.badge)
                                                    .foregroundStyle(gate.state == .pending ? AkortColor.stateNeedsYou : AkortColor.stateRunning)
                                                }
                                                if let adoption = nodeAdoption {
                                                    Text(
                                                        String.localizedStringWithFormat(
                                                            String(localized: "chat.tree.adopted_pill", table: "Chat"),
                                                            String(adoption.adoptedAtSha.prefix(8))
                                                        )
                                                    )
                                                    .font(AkortTypography.mono)
                                                    .foregroundStyle(AkortColor.tertiary)
                                                }
                                            }
                                        }
                                        .frame(maxWidth: .infinity, alignment: .leading)
                                        .contentShape(Rectangle())
                                    }
                                    .buttonStyle(.plain)
                                    .accessibilityIdentifier("tree.row.\(node.id)")

                                    if node.foldedCount > 0 {
                                        Button {
                                            if isFoldedExpanded {
                                                expandedFoldedIds.remove(node.id)
                                            } else {
                                                expandedFoldedIds.insert(node.id)
                                            }
                                        } label: {
                                            Text(
                                                isFoldedExpanded
                                                    ? String(localized: "chat.tree.folded_collapse", table: "Chat")
                                                    : String.localizedStringWithFormat(
                                                        String(localized: "chat.tree.folded_badge", table: "Chat"),
                                                        "\(node.foldedCount)"
                                                    )
                                            )
                                            .font(AkortTypography.badge)
                                            .foregroundStyle(AkortColor.accent)
                                            .padding(.horizontal, 8)
                                            .frame(minHeight: AkortMetrics.minHitTarget)
                                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                        }
                                        .buttonStyle(.plain)
                                        .accessibilityIdentifier("tree.folded.toggle.\(node.id)")
                                    }
                                }
                                .padding(.leading, CGFloat(clampedDepth) * AkortMetrics.treeIndentPerLevel + 12)
                                .padding(.trailing, 12)
                                .padding(.vertical, 6)
                                .frame(minHeight: AkortMetrics.treeRowHeight)
                                .background(
                                    isSelected ? AkortColor.raised : AkortColor.panel,
                                    in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                                )
                                .overlay(
                                    RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                                        .stroke(isSelected ? AkortColor.focus : AkortColor.cardEdge, lineWidth: isSelected ? AkortMetrics.focusRingWidth : 1)
                                )

                                if isFoldedExpanded && node.foldedCount > 0 {
                                    Text(
                                        String.localizedStringWithFormat(
                                            String(localized: "chat.tree.folded_expanded_note", table: "Chat"),
                                            "\(node.foldedCount)"
                                        )
                                    )
                                    .font(AkortTypography.metadata)
                                    .foregroundStyle(AkortColor.muted)
                                    .padding(.leading, CGFloat(min(clampedDepth + 1, AkortMetrics.treeMaxVisibleDepth)) * AkortMetrics.treeIndentPerLevel + 12)
                                    .padding(.vertical, 6)
                                    .accessibilityIdentifier("tree.folded.expanded.\(node.id)")
                                }
                            }
                        }
                    }
                    .padding(.horizontal, AkortMetrics.sideGutter)
                    .padding(.top, 10)
                    .padding(.bottom, selectedNode == nil ? 16 : AkortMetrics.treeSheetHeight + 48)
                }
            }

            if let node = selectedNode {
                let selectedPlanNodeId = PlanNodeResolver.planNodeId(forAgentId: node.id, in: store)

                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        VStack(alignment: .leading, spacing: 2) {
                            Text(node.title)
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                            AgentStateBadge(state: node.state, overlay: node.overlay)
                        }
                        Spacer()
                        Button {
                            selectedNode = nil
                            store.selectedNodeId = nil
                        } label: {
                            Image(systemName: "xmark")
                                .foregroundStyle(AkortColor.muted)
                                .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                        }
                        .accessibilityLabel(String(localized: "chat.tree.close_sheet_a11y", table: "Chat"))
                    }

                    if let nodeHandoff = observableHandoff(for: node.threadId) {
                        ContextHandoffNoticeView(notice: nodeHandoff, compact: true)
                    }

                    VStack(spacing: 8) {
                        HStack(spacing: 8) {
                            if let planNodeId = selectedPlanNodeId {
                                Button {
                                    inspectedLaneTarget = TreeLaneInspectionTarget(
                                        planNodeId: planNodeId,
                                        agentId: node.id,
                                        nodeTitle: node.title
                                    )
                                } label: {
                                    Text(String(localized: "chat.tree.inspect_lane", table: "Chat"))
                                        .font(AkortTypography.sectionTitle)
                                        .foregroundStyle(AkortColor.ink)
                                        .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                                }
                                .accessibilityIdentifier("tree.sheet.inspect")
                            }

                            Button {
                                handoffSheetNode = node
                            } label: {
                                Text(String(localized: "chat.tree.route_handoff", table: "Chat"))
                                    .font(AkortTypography.sectionTitle)
                                    .foregroundStyle(AkortColor.accent)
                                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                            }
                            .accessibilityIdentifier("tree.sheet.handoff")
                        }

                        HStack(spacing: 8) {
                            Button {
                            } label: {
                                Text("composer.stop")
                                    .font(AkortTypography.sectionTitle)
                                    .foregroundStyle(AkortColor.disabled)
                                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                            }
                            .disabled(true)
                            .accessibilityHint(String(localized: "chat.thread.stop_unavailable_hint", table: "Chat"))
                            .accessibilityIdentifier("tree.sheet.stop")

                            Button {
                                openThread(for: node)
                            } label: {
                                Text("composer.steer")
                                    .font(AkortTypography.sectionTitle)
                                    .foregroundStyle(AkortColor.ink)
                                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                            }
                            .accessibilityIdentifier("tree.sheet.steer")

                            Button {
                                openThread(for: node)
                            } label: {
                                Text("tree.sheet.thread")
                                    .font(AkortTypography.sectionTitle)
                                    .foregroundStyle(AkortColor.onPrimary)
                                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                            }
                            .accessibilityIdentifier("tree.sheet.thread")
                        }
                    }
                }
                .padding(AkortMetrics.sideGutter)
                .frame(minHeight: AkortMetrics.treeSheetHeight)
                .background(
                    AkortColor.palette,
                    in: RoundedRectangle(cornerRadius: AkortMetrics.bottomSheetRadius, style: .continuous)
                )
                .overlay(
                    RoundedRectangle(cornerRadius: AkortMetrics.bottomSheetRadius, style: .continuous)
                        .stroke(AkortColor.line, lineWidth: 1)
                )
                .padding(.horizontal, 8)
                .padding(.bottom, 8)
                .accessibilityIdentifier("tree.agent.sheet")
            }
        }
        .background(AkortColor.bg)
        .navigationTitle("tab.tree")
        .task(id: store.treeNodes.map(\.id)) {
            refreshCachedHandoffs()
        }
        .navigationDestination(item: $openedThreadDestination) { destination in
            ThreadView(
                store: store,
                mission: destination.mission,
                threadId: destination.threadId,
                focusNodeTitle: destination.nodeTitle
            )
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
        .sheet(item: $handoffSheetNode) { node in
            AgentHandoffControlSheet(
                store: store,
                agentId: node.id,
                agentTitle: node.title,
                missionId: node.missionId,
                latestHandoff: observableHandoff(for: node.threadId),
                onDismiss: { handoffSheetNode = nil }
            )
            .presentationDetents([.large])
            .presentationBackground(AkortColor.palette)
        }
    }

    private func openThread(for node: TreeNodeRow) {
        let matched = store.missions.first { $0.id == node.missionId } ?? activeMission
        guard let mission = matched else { return }
        openedThreadDestination = TreeThreadDestination(
            mission: mission,
            threadId: node.threadId,
            nodeTitle: node.title
        )
    }

    private func routeBadge(for node: TreeNodeRow) -> String? {
        if let handoff = observableHandoff(for: node.threadId) {
            return String.localizedStringWithFormat(
                String(localized: "chat.tree.route_badge", table: "Chat"),
                handoff.toRoute.modelKey,
                handoff.toRoute.poolKey
            )
        }
        if node.depth == 0, let policy = store.fallbackPolicy {
            return String.localizedStringWithFormat(
                String(localized: "chat.tree.route_badge", table: "Chat"),
                policy.primaryModelKey,
                policy.primaryPoolKey
            )
        }
        return nil
    }

    private func designStateShortLabel(_ state: DesignGateState) -> String {
        switch state {
        case .pending: String(localized: "chat.design.state.pending", table: "Chat")
        case .approved: String(localized: "chat.design.state.approved", table: "Chat")
        case .revise: String(localized: "chat.design.state.revise", table: "Chat")
        case .waived: String(localized: "chat.design.state.waived", table: "Chat")
        }
    }
}

private struct TreeLaneInspectionTarget: Identifiable {
    let planNodeId: String
    let agentId: String
    let nodeTitle: String
    var id: String { "\(planNodeId):\(agentId)" }
}

private struct TreeThreadDestination: Hashable {
    let mission: MissionRow
    let threadId: String
    let nodeTitle: String
}

extension MissionRow: Hashable {
    public func hash(into hasher: inout Hasher) {
        hasher.combine(id)
    }
}
