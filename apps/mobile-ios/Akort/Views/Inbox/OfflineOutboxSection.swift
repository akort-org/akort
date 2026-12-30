import SwiftUI

internal struct RetiredIntentsDiscardControl: View {
    @Bindable var store: AkortMobileStore
    let envId: String
    let buttonIdentifier: String

    @State private var prompt: RetiredIntentsDiscardPrompt?
    @State private var isLoading = false
    @State private var fetchError: String?

    var body: some View {
        Button {
            loadRetiredIntents()
        } label: {
            Text(String(localized: "inbox.outbox.retired_discard_action", table: "Inbox"))
                .font(AkortTypography.badge)
                .foregroundStyle(AkortColor.danger)
                .padding(.horizontal, 12)
                .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
        }
        .disabled(isLoading)
        .accessibilityIdentifier(buttonIdentifier)
        .alert(
            String(localized: "inbox.outbox.retired_discard_title", table: "Inbox"),
            isPresented: Binding(
                get: { prompt != nil || fetchError != nil },
                set: { if !$0 { prompt = nil; fetchError = nil } }
            )
        ) {
            if let active = prompt {
                Button(String(localized: "inbox.outbox.retired_discard_confirm", table: "Inbox"), role: .destructive) {
                    let ids = active.items.map(\.clientRequestId)
                    self.prompt = nil
                    guard !ids.isEmpty else { return }
                    Task { await store.discardRetiredIntents(envId: active.envId, clientRequestIds: ids) }
                }
                .disabled(active.items.isEmpty)
                Button("common.cancel", role: .cancel) {
                    self.prompt = nil
                }
            } else if fetchError != nil {
                Button(String(localized: "inbox.outbox.retired_discard_retry", table: "Inbox")) {
                    loadRetiredIntents()
                }
                Button("common.cancel", role: .cancel) {
                    fetchError = nil
                }
            }
        } message: {
            if let active = prompt {
                Text(retiredMessage(for: active))
            } else if let fetchError {
                Text(
                    InboxFormat.render(
                        String(localized: "inbox.outbox.retired_discard_fetch_failed", table: "Inbox"),
                        ["host": envId, "error": fetchError]
                    )
                )
            }
        }
    }

    private func loadRetiredIntents() {
        isLoading = true
        fetchError = nil
        Task {
            do {
                let items = try await store.fetchRetiredIntents(envId: envId)
                prompt = RetiredIntentsDiscardPrompt(envId: envId, items: items)
            } catch {
                fetchError = error.localizedDescription
            }
            isLoading = false
        }
    }

    private func retiredMessage(for active: RetiredIntentsDiscardPrompt) -> String {
        guard !active.items.isEmpty else {
            return InboxFormat.render(
                String(localized: "inbox.outbox.retired_discard_empty", table: "Inbox"),
                ["host": active.envId]
            )
        }
        let summary = InboxFormat.render(
            String(localized: "inbox.outbox.retired_discard_summary", table: "Inbox"),
            ["host": active.envId, "count": "\(active.items.count)"]
        )
        let previews = active.items.prefix(3).map { item in
            InboxFormat.render(
                String(localized: "inbox.outbox.retired_discard_preview", table: "Inbox"),
                ["body": item.body, "thread": item.threadId]
            )
        }
        var lines = [summary] + previews
        if active.items.count > previews.count {
            lines.append(
                InboxFormat.render(
                    String(localized: "inbox.outbox.retired_discard_more", table: "Inbox"),
                    ["count": "\(active.items.count - previews.count)"]
                )
            )
        }
        return lines.joined(separator: "\n")
    }
}

private struct RetiredIntentsDiscardPrompt: Identifiable {
    let envId: String
    let items: [PendingOutboxItem]
    var id: String { envId }
}

internal struct RefusedOutboxNotice: View {
    let code: String

    var body: some View {
        Text(
            InboxFormat.render(
                String(localized: "inbox.outbox.refused", table: "Inbox"),
                ["code": code]
            )
        )
        .font(AkortTypography.metadata)
        .foregroundStyle(AkortColor.stateFailed)
        .accessibilityIdentifier("outbox.refused")
    }
}

internal struct OutboxSendErrorNotice: View {
    let error: String

    var body: some View {
        Text(
            InboxFormat.render(
                String(localized: "inbox.outbox.send_error", table: "Inbox"),
                ["error": error]
            )
        )
        .font(AkortTypography.metadata)
        .foregroundStyle(AkortColor.stateFailed)
        .accessibilityIdentifier("outbox.send_error")
    }
}

internal struct OfflineOutboxSection: View {
    @Bindable var store: AkortMobileStore

    @State private var isReconciling = false
    @State private var outboxActionFailed = false
    @State private var editingItem: PendingOutboxItem?
    @State private var cancelTarget: PendingOutboxItem?

    private var hostsWithRetiredIntents: [PairedHostRecord] {
        store.pairedHosts.filter(\.hasRetiredIntents)
    }

    private var hasOutboxFailure: Bool {
        (outboxActionFailed && !store.pendingOutbox.isEmpty) || store.pendingOutbox.contains { $0.sendError != nil }
    }

    private var outboxStateLabel: String {
        if isReconciling {
            return String(localized: "inbox.outbox.state_reconciling", table: "Inbox")
        }
        if hasOutboxFailure {
            return String(localized: "inbox.outbox.state_failed", table: "Inbox")
        }
        if store.isEnvironmentDisconnected {
            return String(localized: "inbox.outbox.state_offline", table: "Inbox")
        }
        if !store.pendingOutbox.isEmpty {
            return String(localized: "inbox.outbox.state_queued", table: "Inbox")
        }
        return String(localized: "inbox.outbox.state_clear", table: "Inbox")
    }

    private var outboxStateColor: Color {
        if isReconciling {
            return AkortColor.stateWaiting
        }
        if hasOutboxFailure {
            return AkortColor.stateFailed
        }
        if store.isEnvironmentDisconnected || !store.pendingOutbox.isEmpty {
            return AkortColor.reconnect
        }
        return AkortColor.stateRunning
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Image(systemName: store.isEnvironmentDisconnected ? "wifi.slash" : "tray.full")
                    .foregroundStyle(outboxStateColor)
                VStack(alignment: .leading, spacing: 2) {
                    Text(String(localized: "inbox.outbox.title", table: "Inbox"))
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Text(
                        InboxFormat.render(
                            String(localized: "inbox.outbox.status_summary", table: "Inbox"),
                            [
                                "state": outboxStateLabel,
                                "count": "\(store.pendingOutbox.count)"
                            ]
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(outboxStateColor)
                }
                Spacer()
                if !store.pendingOutbox.isEmpty {
                    Button {
                        Task {
                            isReconciling = true
                            outboxActionFailed = false
                            store.lastBridgeError = nil
                            await store.flushOutbox()
                            outboxActionFailed = store.lastBridgeError != nil
                            isReconciling = false
                        }
                    } label: {
                        Text(
                            isReconciling
                                ? String(localized: "inbox.outbox.reconciling_action", table: "Inbox")
                                : String(localized: "inbox.outbox.flush_now", table: "Inbox")
                        )
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 10)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    }
                    .disabled(store.isEnvironmentDisconnected || isReconciling)
                    .accessibilityIdentifier("inbox.outbox.flush")
                }
            }

            if store.isEnvironmentDisconnected {
                Text(String(localized: "inbox.outbox.offline_hint", table: "Inbox"))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.reconnect)
            }

            if !store.pendingOutbox.isEmpty {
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
                                    store.prefillDraft(store.outboxEdit(item), with: item.body)
                                    editingItem = item
                                } label: {
                                    Text(String(localized: "inbox.outbox.edit", table: "Inbox"))
                                        .font(AkortTypography.badge)
                                        .foregroundStyle(AkortColor.ink)
                                        .padding(.horizontal, 12)
                                        .frame(minHeight: AkortMetrics.minHitTarget)
                                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                }
                                .accessibilityIdentifier("inbox.outbox.edit.\(item.clientRequestId)")
                            }

                            Button {
                                cancelTarget = item
                            } label: {
                                Text(String(localized: "inbox.outbox.cancel_entry", table: "Inbox"))
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.danger)
                                    .padding(.horizontal, 12)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                            .accessibilityIdentifier("inbox.outbox.cancel.\(item.clientRequestId)")
                        }
                    }
                    .padding(12)
                    .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .accessibilityIdentifier("inbox.outbox.item.\(item.clientRequestId)")
                }
            }

            ForEach(hostsWithRetiredIntents) { host in
                VStack(alignment: .leading, spacing: 4) {
                    Text(InboxFormat.retiredIntentsSummary(host))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.reconnect)
                    Text(String(localized: "inbox.outbox.retired_intents_note", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                    RetiredIntentsDiscardControl(
                        store: store,
                        envId: host.envId,
                        buttonIdentifier: "inbox.outbox.retired_discard.\(host.envId)"
                    )
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .accessibilityIdentifier("inbox.outbox.retired_intents.\(host.envId)")
            }
        }
        .padding(14)
        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                .stroke(store.isEnvironmentDisconnected ? AkortColor.reconnect : AkortColor.cardEdge, lineWidth: 1)
        )
        .accessibilityIdentifier("inbox.outbox.section")
        .onChange(of: store.composerEnvironmentId) {
            editingItem = nil
            cancelTarget = nil
        }
        .sheet(item: $editingItem) { item in
            let edited = store.outboxEdit(item)
            VStack(alignment: .leading, spacing: 14) {
                Text(String(localized: "inbox.outbox.edit_sheet_title", table: "Inbox"))
                    .font(AkortTypography.navTitle)
                    .foregroundStyle(AkortColor.ink)
                Text("\(item.environmentId) · \(item.threadId)")
                    .font(AkortTypography.mono)
                    .foregroundStyle(AkortColor.muted)

                TextField(
                    String(localized: "inbox.outbox.edit_placeholder", table: "Inbox"),
                    text: store.draftBinding(edited.token)
                )
                .font(AkortTypography.editable)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )
                .accessibilityIdentifier("inbox.outbox.edit_input")

                HStack(spacing: 10) {
                    Button("common.cancel") {
                        store.discardDrafts([edited.token])
                        editingItem = nil
                    }
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.ink)

                    Button("common.save") {
                        let reqId = item.clientRequestId
                        outboxActionFailed = false
                        store.lastBridgeError = nil
                        let edit = store.submitDrafts([edited.token]) { texts in
                            await store.editOutboxEntry(clientRequestId: reqId, newBody: texts[0])
                        }
                        Task { outboxActionFailed = !(await edit.value) }
                        editingItem = nil
                    }
                    .disabled(edited.isBlank)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.onPrimary)
                    .accessibilityIdentifier("inbox.outbox.edit_save")
                }
                Spacer()
            }
            .padding(AkortMetrics.sideGutter)
            .background(AkortColor.palette)
            .presentationDetents([.medium])
        }
        .confirmationDialog(
            String(localized: "inbox.outbox.cancel_confirm_title", table: "Inbox"),
            isPresented: Binding(
                get: { cancelTarget != nil },
                set: { if !$0 { cancelTarget = nil } }
            ),
            presenting: cancelTarget
        ) { item in
            Button(String(localized: "inbox.outbox.cancel_confirm_action", table: "Inbox"), role: .destructive) {
                let reqId = item.clientRequestId
                Task {
                    outboxActionFailed = false
                    store.lastBridgeError = nil
                    await store.cancelOutboxEntry(clientRequestId: reqId)
                    outboxActionFailed = store.lastBridgeError != nil
                }
                cancelTarget = nil
            }
            Button("common.cancel", role: .cancel) {
                cancelTarget = nil
            }
        } message: { item in
            Text(
                InboxFormat.render(
                    String(localized: "inbox.outbox.cancel_confirm_message", table: "Inbox"),
                    ["host": item.environmentId]
                )
            )
        }
    }
}
