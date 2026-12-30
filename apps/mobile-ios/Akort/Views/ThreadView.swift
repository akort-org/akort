import Foundation
import SwiftUI

public struct ThreadView: View {
    @Bindable public var store: AkortMobileStore
    public let mission: MissionRow
    public let threadId: String?
    public let focusNodeTitle: String?

    @State private var activeJumpFilter: ThreadJumpFilter = .latest
    @State private var isSteerConfirmPresented: Bool = false
    @State private var isStopConfirmPresented: Bool = false
    @State private var isHandoffControlsPresented: Bool = false
    @State private var isGrantsSheetPresented: Bool = false
    @State private var inspectedSpawnTarget: SpawnInspectionTarget?
    @State private var editingOutboxItem: PendingOutboxItem?
    @State private var editingOutboxText: String = ""
    @State private var cachedHandoff: HandoffNoticeRecord?

    public init(
        store: AkortMobileStore,
        mission: MissionRow,
        threadId: String? = nil,
        focusNodeTitle: String? = nil
    ) {
        self.store = store
        self.mission = mission
        self.threadId = threadId
        self.focusNodeTitle = focusNodeTitle
    }

    private var currentMission: MissionRow {
        store.missions.first(where: { $0.id == mission.id }) ?? mission
    }

    private var activeThreadId: String {
        threadId ?? currentMission.rootThreadId
    }

    private var activeAgentId: String? {
        PlanNodeResolver.agentId(forThreadId: activeThreadId, in: store)
    }

    private var activeTurnId: String {
        (store.messagesByThread[activeThreadId] ?? [])
            .sorted { lhs, rhs in
                if lhs.ordinal != rhs.ordinal {
                    return lhs.ordinal < rhs.ordinal
                }
                return lhs.id < rhs.id
            }
            .last(where: { !$0.turnId.isEmpty })?
            .turnId ?? ""
    }

    private var activePlanNodeId: String? {
        guard let activeAgentId else { return nil }
        return PlanNodeResolver.planNodeId(forAgentId: activeAgentId, in: store)
    }

    private var navigationLabel: String {
        focusNodeTitle ?? currentMission.title
    }

    private func computeSortedMessages() -> [ThreadMessage] {
        let all = (store.messagesByThread[activeThreadId] ?? []).sorted { lhs, rhs in
            if lhs.ordinal != rhs.ordinal {
                return lhs.ordinal < rhs.ordinal
            }
            return lhs.id < rhs.id
        }
        switch activeJumpFilter {
        case .decisions: return all.filter(\.isDecision)
        case .errors: return all.filter(\.isError)
        case .latest: return all
        }
    }

    private var threadOutbox: [PendingOutboxItem] {
        store.pendingOutbox.filter { $0.threadId == activeThreadId }
    }

    private var missionDesignGates: [DesignGateRecord] {
        let planNodeId = activePlanNodeId
        return store.designGates.filter { gate in
            gate.missionId == mission.id || (planNodeId != nil && gate.nodeId == planNodeId)
        }
    }

    private func draftBinding(_ shown: ComposerDraft) -> Binding<String> {
        Binding(
            get: { store.composerDraft(threadId: shown.token.threadId).text },
            set: { store.updateDraft(shown.token, text: $0) }
        )
    }

    public var body: some View {
        let visibleMessages = computeSortedMessages()
        let latestHandoff = visibleMessages.last(where: { $0.handoff != nil })?.handoff ?? cachedHandoff
        let lastMessageId = visibleMessages.last?.id
        // Read once, so that a control hands back the text it showed with the token of that text.
        let draft = store.composerDraft(threadId: activeThreadId)

        VStack(spacing: 0) {
            if store.confirmedRecoveryBannerCount > 0 {
                RecoveryBannerView(store: store)
                    .padding(.horizontal, AkortMetrics.sideGutter)
                    .padding(.top, 8)
            }

            if let error = store.lastBridgeError, !error.isEmpty {
                HStack(spacing: 8) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(AkortColor.danger)
                    Text(error)
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.ink)
                        .lineLimit(2)
                    Spacer()
                }
                .padding(.horizontal, 12)
                .padding(.vertical, 8)
                .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .padding(.horizontal, AkortMetrics.sideGutter)
                .padding(.top, 6)
                .accessibilityIdentifier("thread.error.banner")
            }

            HStack(spacing: 8) {
                AgentStateBadge(state: currentMission.state, overlay: currentMission.overlay)
                if currentMission.isPausedOrPausing {
                    Text(LocalizedStringKey(currentMission.pausePhase.lowercased() == "paused" ? "thread.mission.paused_badge" : "thread.mission.pausing_badge"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.reconnect)
                        .padding(.horizontal, 8)
                        .padding(.vertical, 3)
                        .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                        .accessibilityIdentifier("thread.mission.pause_badge")
                }
                Spacer()
                Button {
                    let missionId = currentMission.id
                    let shouldResume = currentMission.isPausedOrPausing
                    Task {
                        if shouldResume {
                            await store.resumeMission(missionId: missionId)
                        } else {
                            await store.pauseMission(missionId: missionId)
                        }
                    }
                } label: {
                    HStack(spacing: 4) {
                        Image(systemName: currentMission.isPausedOrPausing ? "play.fill" : "pause.fill")
                            .font(.system(size: 11, weight: .semibold))
                        Text(LocalizedStringKey(currentMission.isPausedOrPausing ? "thread.mission.resume" : "thread.mission.pause"))
                            .font(AkortTypography.badge)
                    }
                    .foregroundStyle(
                        store.isEnvironmentDisconnected
                            ? AkortColor.disabled
                            : (currentMission.isPausedOrPausing ? AkortColor.stateRunning : AkortColor.reconnect)
                    )
                    .padding(.horizontal, 10)
                    .frame(minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                }
                .disabled(store.isEnvironmentDisconnected)
                .accessibilityIdentifier(currentMission.isPausedOrPausing ? "thread.mission.resume" : "thread.mission.pause")

                HStack(spacing: 4) {
                    Image(systemName: store.isEnvironmentDisconnected ? "wifi.slash" : "dot.radiowaves.left.and.right")
                        .font(.system(size: 11, weight: .semibold))
                    Text(
                        store.isEnvironmentDisconnected
                            ? String(localized: "chat.thread.offline_cached", table: "Chat")
                            : String(localized: "chat.thread.live_streaming", table: "Chat")
                    )
                    .font(AkortTypography.badge)
                }
                .foregroundStyle(store.isEnvironmentDisconnected ? AkortColor.reconnect : AkortColor.stateRunning)
                .accessibilityIdentifier("thread.stream.status")
            }
            .padding(.horizontal, AkortMetrics.sideGutter)
            .padding(.top, 8)

            HStack(spacing: 8) {
                ForEach(ThreadJumpFilter.allCases) { filter in
                    Button {
                        activeJumpFilter = filter
                    } label: {
                        Text(filter.labelKey)
                            .font(AkortTypography.badge)
                            .foregroundStyle(activeJumpFilter == filter ? AkortColor.ink : AkortColor.muted)
                            .padding(.horizontal, 12)
                            .frame(minHeight: AkortMetrics.minHitTarget)
                            .background(
                                activeJumpFilter == filter ? AkortColor.raised : AkortColor.panel,
                                in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            )
                    }
                    .accessibilityIdentifier("thread.filter.\(filter.rawValue)")
                }
                Spacer()
                Button {
                    isHandoffControlsPresented = true
                } label: {
                    Image(systemName: "arrow.triangle.swap")
                        .foregroundStyle(AkortColor.accent)
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                }
                .accessibilityLabel(String(localized: "chat.thread.route_controls", table: "Chat"))
                .accessibilityIdentifier("thread.route.button")

                Button {
                    isGrantsSheetPresented = true
                } label: {
                    Image(systemName: "person.badge.key")
                        .foregroundStyle(AkortColor.muted)
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                }
                .accessibilityLabel(String(localized: "chat.thread.grants_title", table: "Chat"))
                .accessibilityIdentifier("thread.grants.button")
            }
            .padding(.horizontal, AkortMetrics.sideGutter)
            .padding(.vertical, 8)

            ScrollViewReader { proxy in
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 10) {
                        if let handoff = latestHandoff {
                            Button {
                                isHandoffControlsPresented = true
                            } label: {
                                VStack(alignment: .leading, spacing: 4) {
                                    Text(String(localized: "chat.thread.handoff_banner_title", table: "Chat"))
                                        .font(AkortTypography.badge)
                                        .foregroundStyle(AkortColor.accent)
                                    ContextHandoffNoticeView(notice: handoff, compact: true)
                                }
                            }
                            .buttonStyle(.plain)
                            .accessibilityIdentifier("thread.latest_handoff.banner")
                        }

                        if !missionDesignGates.isEmpty {
                            VStack(alignment: .leading, spacing: 8) {
                                Text(String(localized: "chat.thread.design_section_title", table: "Chat"))
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.muted)
                                ForEach(missionDesignGates) { gate in
                                    DesignPreviewCardView(store: store, gate: gate)
                                }
                            }
                            .accessibilityIdentifier("thread.design_gates.section")
                        }

                        if visibleMessages.isEmpty {
                            Text(String(localized: "chat.thread.empty", table: "Chat"))
                                .font(AkortTypography.metadata)
                                .foregroundStyle(AkortColor.muted)
                                .padding(12)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                        } else {
                            ForEach(visibleMessages) { message in
                                let resolvedSpawnPlanNodeId = message.spawnSubtreeNodeId.flatMap {
                                    PlanNodeResolver.planNodeId(forAgentId: $0, in: store)
                                }
                                ThreadMessageCard(
                                    store: store,
                                    message: message,
                                    canInspectSpawn: resolvedSpawnPlanNodeId != nil,
                                    onInspectSpawn: { agentId, label in
                                        if let planNodeId = PlanNodeResolver.planNodeId(forAgentId: agentId, in: store) {
                                            inspectedSpawnTarget = SpawnInspectionTarget(
                                                planNodeId: planNodeId,
                                                agentId: agentId,
                                                title: label
                                            )
                                        }
                                    }
                                )
                                .id(message.id)
                            }
                        }

                        if !threadOutbox.isEmpty {
                            VStack(alignment: .leading, spacing: 8) {
                                HStack {
                                    Text(String(localized: "chat.thread.outbox_title", table: "Chat"))
                                        .font(AkortTypography.badge)
                                        .foregroundStyle(AkortColor.stateQueued)
                                    Spacer()
                                    if !store.isEnvironmentDisconnected {
                                        Button {
                                            Task { await store.flushOutbox() }
                                        } label: {
                                            Text(String(localized: "chat.thread.outbox_flush", table: "Chat"))
                                                .font(AkortTypography.badge)
                                                .foregroundStyle(AkortColor.accent)
                                                .padding(.horizontal, 10)
                                                .frame(minHeight: AkortMetrics.minHitTarget)
                                        }
                                        .accessibilityIdentifier("thread.outbox.flush")
                                    }
                                }

                                ForEach(threadOutbox) { item in
                                    VStack(alignment: .leading, spacing: 6) {
                                        HStack {
                                            Text(item.body)
                                                .textSelection(.enabled)
                                                .font(AkortTypography.body)
                                                .foregroundStyle(AkortColor.body)
                                            Spacer()
                                            Text(item.createdAtLabel)
                                                .font(AkortTypography.badge)
                                                .foregroundStyle(AkortColor.stateQueued)
                                        }
                                        if let code = item.refusedCode {
                                            RefusedOutboxNotice(code: code)
                                        }
                                        if let error = item.sendError {
                                            OutboxSendErrorNotice(error: error)
                                        }
                                        HStack(spacing: 8) {
                                            if item.refusedCode == nil {
                                                Button {
                                                    editingOutboxItem = item
                                                    editingOutboxText = item.body
                                                } label: {
                                                    Text(String(localized: "chat.thread.outbox_edit", table: "Chat"))
                                                        .font(AkortTypography.badge)
                                                        .foregroundStyle(AkortColor.ink)
                                                        .padding(.horizontal, 10)
                                                        .frame(minHeight: AkortMetrics.minHitTarget)
                                                        .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                                }
                                                .accessibilityIdentifier("thread.outbox.edit.\(item.clientRequestId)")
                                            }

                                            Button {
                                                Task { await store.cancelOutboxEntry(clientRequestId: item.clientRequestId) }
                                            } label: {
                                                Text(String(localized: "chat.thread.outbox_cancel", table: "Chat"))
                                                    .font(AkortTypography.badge)
                                                    .foregroundStyle(AkortColor.danger)
                                                    .padding(.horizontal, 10)
                                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                                    .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                            }
                                            .accessibilityIdentifier("thread.outbox.cancel.\(item.clientRequestId)")
                                            Spacer()
                                        }
                                    }
                                    .padding(12)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                                    .accessibilityIdentifier("thread.outbox.item.\(item.clientRequestId)")
                                }
                            }
                        }
                    }
                    .padding(.horizontal, AkortMetrics.sideGutter)
                    .padding(.bottom, 12)
                }
                .onChange(of: lastMessageId) { _, nextLastId in
                    if activeJumpFilter == .latest, let nextLastId {
                        proxy.scrollTo(nextLastId, anchor: .bottom)
                    }
                }
            }

            // 358x106 r20 composer aligned to board 302
            VStack(spacing: 8) {
                TextField("composer.placeholder", text: draftBinding(draft), axis: .vertical)
                    .font(AkortTypography.editable)
                    .foregroundStyle(AkortColor.ink)
                    .lineLimit(1...3)
                    .accessibilityIdentifier("thread.composer.input")

                HStack(spacing: 8) {
                    let hasDraft = !draft.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                    if store.isEnvironmentDisconnected {
                        Button {
                            guard let claim = store.claimDraft(draft.token, text: draft.text) else { return }
                            store.startQueueing(claim)
                        } label: {
                            Text("composer.queue_offline")
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(hasDraft ? AkortColor.onPrimary : AkortColor.disabled)
                                .padding(.horizontal, 14)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                                .background(hasDraft ? AkortColor.primary : AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        }
                        .disabled(!hasDraft)
                        .accessibilityIdentifier("thread.composer.queue")
                    } else {
                        Button {
                            guard let claim = store.claimDraft(draft.token, text: draft.text) else { return }
                            Task { await store.sendDraft(claim) }
                        } label: {
                            Text("composer.send")
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(hasDraft ? AkortColor.onPrimary : AkortColor.disabled)
                                .padding(.horizontal, 14)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                                .background(hasDraft ? AkortColor.primary : AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        }
                        .disabled(!hasDraft)
                        .accessibilityIdentifier("thread.composer.send")

                        Button {
                            isSteerConfirmPresented = true
                        } label: {
                            Text("composer.steer")
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(activeAgentId != nil && hasDraft ? AkortColor.ink : AkortColor.disabled)
                                .padding(.horizontal, 12)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                                .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        }
                        .disabled(activeAgentId == nil || !hasDraft)
                        .accessibilityIdentifier("thread.composer.steer")

                        Button {
                            isStopConfirmPresented = true
                        } label: {
                            Text("composer.stop")
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(activeAgentId != nil ? AkortColor.danger : AkortColor.disabled)
                                .padding(.horizontal, 12)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                                .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        }
                        .disabled(activeAgentId == nil)
                        .accessibilityIdentifier("thread.composer.stop")
                    }

                    Spacer()
                }
            }
            .padding(12)
            .frame(minHeight: AkortMetrics.composerHeight)
            .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: AkortMetrics.composerRadius, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: AkortMetrics.composerRadius, style: .continuous)
                    .stroke(AkortColor.inputEdge, lineWidth: 1)
            )
            .padding(.horizontal, AkortMetrics.sideGutter)
            .padding(.bottom, 8)
        }
        .background(AkortColor.bg)
        .navigationTitle(navigationLabel)
        .navigationBarTitleDisplayMode(.inline)
        .toolbar(.hidden, for: .tabBar)
        .task(id: activeThreadId) {
            if store.selectedMissionId != mission.id {
                await store.selectMission(mission.id)
            }
            await store.openThread(threadId: activeThreadId)
            cachedHandoff = store.latestHandoff(threadId: activeThreadId)
        }
        .onDisappear {
            let closingId = activeThreadId
            Task { await store.closeThread(threadId: closingId) }
        }
        .confirmationDialog("composer.steer_confirm", isPresented: $isSteerConfirmPresented) {
            Button("composer.steer_send_now") {
                guard let agentId = activeAgentId else {
                    store.lastBridgeError = String(localized: "error.agent_not_bound")
                    return
                }
                let text = draft.text
                let turnId = activeTurnId
                let thread = activeThreadId
                Task {
                    await store.steerAgent(agentId: agentId, turnId: turnId, method: .sendNow, text: text, threadId: thread)
                }
            }
            Button("composer.steer_safe_restart") {
                guard let agentId = activeAgentId else {
                    store.lastBridgeError = String(localized: "error.agent_not_bound")
                    return
                }
                let text = draft.text
                let turnId = activeTurnId
                let thread = activeThreadId
                Task {
                    await store.steerAgent(agentId: agentId, turnId: turnId, method: .safeRestart, text: text, threadId: thread)
                }
            }
            Button("common.cancel", role: .cancel) {}
        }
        .confirmationDialog("composer.stop_confirm", isPresented: $isStopConfirmPresented) {
            Button("composer.stop_confirm_action", role: .destructive) {
                guard let agentId = activeAgentId else {
                    store.lastBridgeError = String(localized: "error.agent_not_bound")
                    return
                }
                let turnId = activeTurnId
                Task {
                    await store.stopAgent(agentId: agentId, turnId: turnId)
                }
            }
            Button("common.cancel", role: .cancel) {}
        }
        .sheet(isPresented: $isHandoffControlsPresented) {
            AgentHandoffControlSheet(
                store: store,
                agentId: activeAgentId,
                agentTitle: navigationLabel,
                missionId: mission.id,
                latestHandoff: latestHandoff,
                onDismiss: { isHandoffControlsPresented = false }
            )
            .presentationDetents([.large])
            .presentationBackground(AkortColor.palette)
        }
        .sheet(isPresented: $isGrantsSheetPresented) {
            ThreadReadGrantsSheet(
                store: store,
                threadId: activeThreadId,
                onDismiss: { isGrantsSheetPresented = false }
            )
            .presentationDetents([.medium, .large])
            .presentationBackground(AkortColor.palette)
        }
        .sheet(item: $inspectedSpawnTarget) { target in
            LaneInspectionSheet(
                store: store,
                planNodeId: target.planNodeId,
                agentId: target.agentId,
                nodeTitle: target.title,
                onDismiss: { inspectedSpawnTarget = nil }
            )
            .presentationDetents([.medium, .large])
            .presentationBackground(AkortColor.palette)
        }
        .sheet(item: $editingOutboxItem) { item in
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text(String(localized: "chat.thread.outbox_edit_title", table: "Chat"))
                        .font(AkortTypography.navTitle)
                        .foregroundStyle(AkortColor.ink)
                    Spacer()
                    Button("common.cancel") {
                        editingOutboxItem = nil
                    }
                    .foregroundStyle(AkortColor.muted)
                    .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }

                TextField("composer.placeholder", text: $editingOutboxText, axis: .vertical)
                    .font(AkortTypography.editable)
                    .foregroundStyle(AkortColor.ink)
                    .lineLimit(2...5)
                    .padding(12)
                    .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(AkortColor.inputEdge, lineWidth: 1)
                    )

                Spacer()

                Button {
                    let body = editingOutboxText
                    let requestId = item.clientRequestId
                    editingOutboxItem = nil
                    Task { await store.editOutboxEntry(clientRequestId: requestId, newBody: body) }
                } label: {
                    Text("common.save")
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.onPrimary)
                        .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                }
                .disabled(editingOutboxText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
            .padding(AkortMetrics.sideGutter)
            .background(AkortColor.palette)
            .presentationDetents([.medium])
        }
    }
}

private struct SpawnInspectionTarget: Identifiable, Equatable {
    let planNodeId: String
    let agentId: String
    let title: String
    var id: String { "\(planNodeId):\(agentId)" }
}

private struct ThreadMessageCard: View {
    @Bindable var store: AkortMobileStore
    let message: ThreadMessage
    let canInspectSpawn: Bool
    let onInspectSpawn: (String, String) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                Text(message.author)
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Text(message.roleBadge)
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.muted)
                if message.ordinal > 0 {
                    Text(
                        String.localizedStringWithFormat(
                            String(localized: "chat.thread.ordinal_badge", table: "Chat"),
                            "\(message.ordinal)"
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.tertiary)
                }
                Spacer()
                Text(message.timestamp)
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.tertiary)
            }

            InertRichContentView(markdown: message.body)

            if !message.attachments.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    ForEach(message.attachments) { attachment in
                        AuthorizedArtifactCardView(store: store, attachment: attachment)
                    }
                }
            }

            if let handoff = message.handoff {
                ContextHandoffNoticeView(notice: handoff, compact: false)
            }

            if let spawnLabel = message.spawnLabel {
                let spawnContent = HStack(spacing: 6) {
                    Image(systemName: "point.3.connected.trianglepath.dotted")
                        .foregroundStyle(AkortColor.accent)
                    Text(spawnLabel)
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.ink)
                    Spacer()
                    if canInspectSpawn {
                        Image(systemName: "chevron.right")
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(AkortColor.muted)
                    }
                }
                .padding(.horizontal, 10)
                .frame(minHeight: AkortMetrics.minHitTarget)
                .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))

                if canInspectSpawn, let spawnId = message.spawnSubtreeNodeId, !spawnId.isEmpty {
                    Button {
                        onInspectSpawn(spawnId, spawnLabel)
                    } label: {
                        spawnContent
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("thread.spawn.\(spawnId)")
                } else {
                    spawnContent
                        .accessibilityIdentifier("thread.spawn.\(message.spawnSubtreeNodeId ?? message.id)")
                }
            }
        }
        .padding(12)
        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                .stroke(borderColor, lineWidth: 1)
        )
        .accessibilityIdentifier("thread.message.\(message.id)")
    }

    private var borderColor: Color {
        if message.isError { return AkortColor.stateFailed.opacity(0.6) }
        if message.isDecision { return AkortColor.stateNeedsYou.opacity(0.55) }
        return AkortColor.cardEdge
    }
}

private struct ThreadReadGrantsSheet: View {
    @Bindable var store: AkortMobileStore
    let threadId: String
    let onDismiss: () -> Void

    @State private var granteeId: String = ""
    @State private var granteeKind: ThreadReadGranteeKind = .agent

    private var grants: [ThreadReadGrantRecord] {
        store.threadReadGrants.filter { $0.threadId == threadId }
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text(String(localized: "chat.thread.grants_title", table: "Chat"))
                        .font(AkortTypography.navTitle)
                        .foregroundStyle(AkortColor.ink)
                    Spacer()
                    Button(String(localized: "chat.common.close", table: "Chat"), action: onDismiss)
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }

                VStack(alignment: .leading, spacing: 8) {
                    TextField(
                        String(localized: "chat.thread.grants_grantee_placeholder", table: "Chat"),
                        text: $granteeId
                    )
                    .font(AkortTypography.editable)
                    .foregroundStyle(AkortColor.ink)
                    .padding(10)
                    .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .stroke(AkortColor.inputEdge, lineWidth: 1)
                    )

                    HStack(spacing: 8) {
                        kindChip(.agent, label: String(localized: "chat.thread.grants_agent", table: "Chat"))
                        kindChip(.principal, label: String(localized: "chat.thread.grants_principal", table: "Chat"))
                        Spacer()
                        Button {
                            let target = granteeId.trimmingCharacters(in: .whitespacesAndNewlines)
                            guard !target.isEmpty else { return }
                            granteeId = ""
                            Task {
                                await store.createThreadReadGrant(
                                    threadId: threadId,
                                    granteeId: target,
                                    granteeKind: granteeKind
                                )
                            }
                        } label: {
                            Text(String(localized: "chat.thread.grants_add", table: "Chat"))
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.onPrimary)
                                .padding(.horizontal, 12)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                                .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        }
                        .disabled(store.isEnvironmentDisconnected || granteeId.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    }
                }

                if grants.isEmpty {
                    Text(String(localized: "chat.thread.grants_empty", table: "Chat"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                } else {
                    ForEach(grants) { grant in
                        HStack {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(grant.granteeId)
                                    .font(AkortTypography.sectionTitle)
                                    .foregroundStyle(AkortColor.ink)
                                Text(
                                    grant.revokedAtMs == nil
                                        ? String(localized: "chat.thread.grants_active", table: "Chat")
                                        : String(localized: "chat.thread.grants_revoked", table: "Chat")
                                )
                                .font(AkortTypography.badge)
                                .foregroundStyle(grant.revokedAtMs == nil ? AkortColor.stateRunning : AkortColor.muted)
                            }
                            Spacer()
                            if grant.revokedAtMs == nil {
                                Button {
                                    Task { await store.revokeThreadReadGrant(grantId: grant.id) }
                                } label: {
                                    Text(String(localized: "chat.thread.grants_revoke", table: "Chat"))
                                        .font(AkortTypography.badge)
                                        .foregroundStyle(AkortColor.danger)
                                        .padding(.horizontal, 10)
                                        .frame(minHeight: AkortMetrics.minHitTarget)
                                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                }
                                .disabled(store.isEnvironmentDisconnected)
                            }
                        }
                        .padding(10)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    }
                }
            }
            .padding(AkortMetrics.sideGutter)
        }
        .background(AkortColor.palette)
        .task {
            await store.refreshThreadReadGrants()
        }
    }

    private func kindChip(_ kind: ThreadReadGranteeKind, label: String) -> some View {
        Button {
            granteeKind = kind
        } label: {
            Text(label)
                .font(AkortTypography.badge)
                .foregroundStyle(granteeKind == kind ? AkortColor.ink : AkortColor.muted)
                .padding(.horizontal, 10)
                .frame(minHeight: AkortMetrics.minHitTarget)
                .background(
                    granteeKind == kind ? AkortColor.raised : AkortColor.panel,
                    in: RoundedRectangle(cornerRadius: 8, style: .continuous)
                )
        }
        .buttonStyle(.plain)
    }
}

public enum ThreadJumpFilter: String, CaseIterable, Identifiable {
    case latest
    case decisions
    case errors

    public var id: String { rawValue }

    public var labelKey: LocalizedStringKey {
        switch self {
        case .latest: "thread.jump.latest"
        case .decisions: "thread.jump.decisions"
        case .errors: "thread.jump.errors"
        }
    }
}

public struct RecoveryBannerView: View {
    @Bindable public var store: AkortMobileStore

    public init(store: AkortMobileStore) {
        self.store = store
    }

    public var body: some View {
        let count = store.confirmedRecoveryBannerCount
        if count > 0 {
            HStack(spacing: 10) {
                Image(systemName: "arrow.clockwise")
                    .foregroundStyle(AkortColor.reconnect)
                Text(
                    String.localizedStringWithFormat(
                        String(localized: "chat.recovery.banner_title", table: "Chat"),
                        "\(count)"
                    )
                )
                .font(AkortTypography.badge)
                .foregroundStyle(AkortColor.ink)
                .lineLimit(2)
                Spacer()
                Button {
                    Task { await store.resumeAllUnresolvedLeads() }
                } label: {
                    Text("recovery.resume_all")
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.reconnect)
                        .padding(.horizontal, 10)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                .disabled(store.isResumingRecovery)
                .accessibilityIdentifier("recovery.resume_all.button")

                Button {
                    store.dismissRecoveryBanner()
                } label: {
                    Image(systemName: "xmark")
                        .foregroundStyle(AkortColor.muted)
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }
                .accessibilityLabel(String(localized: "chat.recovery.dismiss_a11y", table: "Chat"))
            }
            .padding(.horizontal, 12)
            .padding(.vertical, 6)
            .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                    .stroke(AkortColor.reconnect.opacity(0.45), lineWidth: 1)
            )
            .accessibilityIdentifier("recovery.banner")
        }
    }
}
