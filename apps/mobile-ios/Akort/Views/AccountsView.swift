import SwiftUI

public struct AccountsView: View {
    @Bindable public var store: AkortMobileStore

    @State private var searchQuery: String = ""
    @State private var stagedPolicy: FallbackPolicy?
    @State private var forceMigrateTarget: AccountRecord?
    @State private var isAddSourceSheetPresented: Bool = false
    @State private var editingSource: AccountSourceRecord?
    @State private var removeSourceTarget: AccountSourceRecord?

    public init(store: AkortMobileStore) {
        self.store = store
    }

    private var filteredSources: [AccountSourceRecord] {
        let sorted = store.accountSources.sorted {
            if $0.harnessKey != $1.harnessKey { return $0.harnessKey < $1.harnessKey }
            if $0.priority != $1.priority { return $0.priority < $1.priority }
            return $0.id < $1.id
        }
        let q = searchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty else { return sorted }
        return sorted.filter {
            $0.harnessKey.localizedCaseInsensitiveContains(q)
                || $0.label.localizedCaseInsensitiveContains(q)
                || $0.upstreamIdentity.localizedCaseInsensitiveContains(q)
        }
    }

    private var filteredAccounts: [AccountRecord] {
        let q = searchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !q.isEmpty else { return store.accounts }
        return store.accounts.filter {
            $0.harnessName.localizedCaseInsensitiveContains(q)
                || $0.label.localizedCaseInsensitiveContains(q)
        }
    }

    private func sourcesForHarness(_ harnessKey: String) -> [AccountSourceRecord] {
        store.accountSources
            .filter { $0.harnessKey == harnessKey }
            .sorted {
                if $0.priority != $1.priority { return $0.priority < $1.priority }
                return $0.id < $1.id
            }
    }

    private func moveSource(_ source: AccountSourceRecord, offset: Int) {
        var group = sourcesForHarness(source.harnessKey)
        guard let currentIndex = group.firstIndex(where: { $0.id == source.id }) else { return }
        let targetIndex = currentIndex + offset
        guard group.indices.contains(targetIndex) else { return }
        group.swapAt(currentIndex, targetIndex)
        let orderedIds = group.map(\.id)
        Task {
            await store.reorderAccountSources(harnessKey: source.harnessKey, sourceIds: orderedIds)
        }
    }

    public var body: some View {
        ScrollView {
            LazyVStack(alignment: .leading, spacing: 14) {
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
                }

                HStack(spacing: 8) {
                    Image(systemName: "magnifyingglass")
                        .foregroundStyle(AkortColor.muted)
                    TextField("accounts.search", text: $searchQuery)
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

                HStack {
                    Text(String(localized: "accounts.unified_pool.title", table: "Inbox"))
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Spacer()
                    Button {
                        Task { await store.refreshAccountSources() }
                    } label: {
                        Image(systemName: "arrow.clockwise")
                            .foregroundStyle(AkortColor.muted)
                            .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                    }
                    .accessibilityLabel(String(localized: "accounts.unified_pool.refresh", table: "Inbox"))
                    .accessibilityIdentifier("accounts.sources.refresh")

                    Button {
                        isAddSourceSheetPresented = true
                    } label: {
                        Text(String(localized: "accounts.unified_pool.add", table: "Inbox"))
                            .font(AkortTypography.badge)
                            .foregroundStyle(stagedPolicy == nil ? AkortColor.onPrimary : AkortColor.ink)
                            .padding(.horizontal, 12)
                            .frame(minHeight: AkortMetrics.minHitTarget)
                            .background(
                                stagedPolicy == nil ? AkortColor.primary : AkortColor.tray,
                                in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                            )
                    }
                    .accessibilityIdentifier("accounts.sources.add")
                }

                if filteredSources.isEmpty {
                    Text(String(localized: "accounts.unified_pool.empty", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                        .padding(14)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                } else {
                    ForEach(filteredSources) { source in
                        let siblings = sourcesForHarness(source.harnessKey)
                        let idx = siblings.firstIndex(where: { $0.id == source.id }) ?? 0
                        AccountSourcePoolCard(
                            source: source,
                            canMoveUp: idx > 0,
                            canMoveDown: idx + 1 < siblings.count,
                            onToggleEnabled: { nextEnabled in
                                Task {
                                    await store.setAccountSourceEnabled(sourceId: source.id, enabled: nextEnabled)
                                }
                            },
                            onMoveUp: { moveSource(source, offset: -1) },
                            onMoveDown: { moveSource(source, offset: 1) },
                            onEdit: { editingSource = source },
                            onRequestRemove: { removeSourceTarget = source }
                        )
                    }
                }

                Text("accounts.pools_title")
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)

                ForEach(filteredAccounts) { account in
                    let linkedSource = store.accountSources.first { $0.accountId == account.id }
                    AccountPoolCard(
                        account: account,
                        linkedSource: linkedSource,
                        onDrain: {
                            Task {
                                await store.updateAccountStatus(
                                    harnessId: account.harnessId,
                                    accountId: account.id,
                                    status: .draining,
                                    drainPolicy: .keepPins
                                )
                            }
                        },
                        onDisconnect: {
                            Task {
                                await store.updateAccountStatus(
                                    harnessId: account.harnessId,
                                    accountId: account.id,
                                    status: .disconnected,
                                    drainPolicy: .keepPins
                                )
                            }
                        },
                        onRequestForceMigrate: {
                            forceMigrateTarget = account
                        },
                        onReconnect: {
                            Task {
                                await store.updateAccountStatus(
                                    harnessId: account.harnessId,
                                    accountId: account.id,
                                    status: .active,
                                    drainPolicy: .keepPins
                                )
                            }
                        }
                    )
                }

                if let activePolicy = stagedPolicy ?? store.fallbackPolicy {
                    FallbackPolicyEditorSection(
                        policy: activePolicy,
                        hasUnsavedChanges: stagedPolicy != nil,
                        onUpdate: { stagedPolicy = $0 },
                        onCancel: { stagedPolicy = nil },
                        onSave: { updated in
                            Task {
                                await store.saveFallbackPolicy(updated)
                                stagedPolicy = nil
                            }
                        }
                    )
                }
            }
            .padding(.horizontal, AkortMetrics.sideGutter)
            .padding(.vertical, 12)
        }
        .background(AkortColor.bg)
        .navigationTitle("accounts.title")
        .sheet(isPresented: $isAddSourceSheetPresented) {
            AccountSourceEditorSheet(
                existing: nil,
                nextPriority: UInt32(store.accountSources.count),
                onCancel: { isAddSourceSheetPresented = false },
                onSubmit: { input in
                    Task { await store.addAccountSource(input) }
                    isAddSourceSheetPresented = false
                }
            )
        }
        .sheet(item: $editingSource) { source in
            AccountSourceEditorSheet(
                existing: source,
                nextPriority: source.priority,
                onCancel: { editingSource = nil },
                onSubmit: { input in
                    Task { await store.updateAccountSource(input) }
                    editingSource = nil
                }
            )
        }
        .confirmationDialog(
            String(localized: "accounts.source.remove_confirm_title", table: "Inbox"),
            isPresented: Binding(
                get: { removeSourceTarget != nil },
                set: { if !$0 { removeSourceTarget = nil } }
            ),
            presenting: removeSourceTarget
        ) { target in
            Button(String(localized: "accounts.source.remove_confirm_action", table: "Inbox"), role: .destructive) {
                let sourceId = target.id
                Task { await store.removeAccountSource(sourceId: sourceId) }
                removeSourceTarget = nil
            }
            Button("common.cancel", role: .cancel) {
                removeSourceTarget = nil
            }
        } message: { target in
            Text(
                InboxFormat.render(
                    String(localized: "accounts.source.remove_confirm_message", table: "Inbox"),
                    [
                        "harness": target.harnessKey,
                        "label": target.label
                    ]
                )
            )
        }
        .confirmationDialog(
            "accounts.force_migrate_title",
            isPresented: Binding(
                get: { forceMigrateTarget != nil },
                set: { if !$0 { forceMigrateTarget = nil } }
            ),
            presenting: forceMigrateTarget
        ) { target in
            Button("accounts.force_migrate_confirm", role: .destructive) {
                Task {
                    await store.updateAccountStatus(
                        harnessId: target.harnessId,
                        accountId: target.id,
                        status: .disconnected,
                        drainPolicy: .forceMigratePins
                    )
                }
                forceMigrateTarget = nil
            }
            Button("common.cancel", role: .cancel) {
                forceMigrateTarget = nil
            }
        } message: { target in
            Text(
                InboxFormat.render(
                    String(localized: "accounts.force_migrate_message", table: "Inbox"),
                    [
                        "harness": target.harnessName,
                        "label": target.label,
                        "pins": "\(target.activePins)"
                    ]
                )
            )
        }
    }
}

private struct AccountPoolCard: View {
    let account: AccountRecord
    let linkedSource: AccountSourceRecord?
    let onDrain: () -> Void
    let onDisconnect: () -> Void
    let onRequestForceMigrate: () -> Void
    let onReconnect: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack {
                Text("\(account.harnessName) [\(account.label)]")
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Text(account.status.displayName)
                    .font(AkortTypography.badge)
                    .foregroundStyle(account.status == .active ? AkortColor.stateRunning : AkortColor.reconnect)
            }

            Text(
                InboxFormat.render(
                    String(localized: "accounts.card.pins_headroom", table: "Inbox"),
                    [
                        "pins": "\(account.activePins)",
                        "gen": "\(account.pinGeneration)",
                        "headroom": account.headroomSummary
                    ]
                )
            )
            .font(AkortTypography.metadata)
            .foregroundStyle(AkortColor.body)

            Text("\(account.resetFiveHour) · \(account.resetWeekly) · \(account.sampleAge)")
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.muted)

            if let linkedSource {
                QuotaWindowBarView(
                    windowTitle: String(localized: "accounts.quota.window_5h", table: "Inbox"),
                    window: linkedSource.window5h,
                    identifier: "account.card.quota5h.\(account.id)"
                )
                QuotaWindowBarView(
                    windowTitle: String(localized: "accounts.quota.window_7d", table: "Inbox"),
                    window: linkedSource.window7d,
                    identifier: "account.card.quota7d.\(account.id)"
                )
            }

            if let slots = account.localSlotsSummary {
                Text(slots)
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.accent)
            }

            if let rollover = account.rolloverNote {
                Text(rollover)
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.reconnect)
            }

            HStack(spacing: 8) {
                if account.status == .active {
                    Button("accounts.drain", action: onDrain)
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 10)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .accessibilityIdentifier("account.drain.\(account.id)")

                    Button("accounts.disconnect", action: onDisconnect)
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.danger)
                        .padding(.horizontal, 10)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .accessibilityIdentifier("account.disconnect.\(account.id)")

                    if account.activePins > 0 {
                        Button("accounts.force_migrate", action: onRequestForceMigrate)
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.danger)
                            .padding(.horizontal, 10)
                            .frame(minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            .accessibilityIdentifier("account.force_migrate.\(account.id)")
                    }
                } else {
                    Button("accounts.reconnect", action: onReconnect)
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        .accessibilityIdentifier("account.reconnect.\(account.id)")

                    if account.status == .draining, account.activePins > 0 {
                        Button("accounts.force_migrate", action: onRequestForceMigrate)
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.danger)
                            .padding(.horizontal, 10)
                            .frame(minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            .accessibilityIdentifier("account.force_migrate.\(account.id)")
                    }
                }
            }
        }
        .padding(14)
        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                .stroke(AkortColor.cardEdge, lineWidth: 1)
        )
        .accessibilityIdentifier("account.card.\(account.id)")
    }
}

private struct FallbackPolicyEditorSection: View {
    let policy: FallbackPolicy
    let hasUnsavedChanges: Bool
    let onUpdate: (FallbackPolicy) -> Void
    let onCancel: () -> Void
    let onSave: (FallbackPolicy) -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text("accounts.fallback_chain")
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Text(
                    InboxFormat.render(
                        String(localized: "accounts.fallback.scope_rev", table: "Inbox"),
                        [
                            "scope": policy.scopeLabel,
                            "rev": "\(policy.revision)"
                        ]
                    )
                )
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.muted)
            }

            ForEach(Array(policy.entries.enumerated()), id: \.element.id) { idx, entry in
                HStack(spacing: 8) {
                    VStack(alignment: .leading, spacing: 2) {
                        Text("\(idx + 1). \(entry.harnessDisplay) · \(entry.model)")
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.ink)
                        Text(
                            InboxFormat.render(
                                String(localized: "accounts.fallback.entry_meta", table: "Inbox"),
                                [
                                    "pool": entry.poolLabel,
                                    "effort": entry.effort
                                ]
                            )
                        )
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                        if let skippedReason = entry.skippedReason, !entry.eligible {
                            Text(skippedReason)
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.reconnect)
                        }
                    }
                    Spacer()
                    Button {
                        guard idx > 0 else { return }
                        var next = policy
                        next.entries.swapAt(idx, idx - 1)
                        onUpdate(next)
                    } label: {
                        Image(systemName: "arrow.up")
                            .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                    }
                    .disabled(idx == 0)
                    .accessibilityLabel(String(localized: "accounts.fallback.move_up", table: "Inbox"))

                    Button {
                        guard idx + 1 < policy.entries.count else { return }
                        var next = policy
                        next.entries.swapAt(idx, idx + 1)
                        onUpdate(next)
                    } label: {
                        Image(systemName: "arrow.down")
                            .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                    }
                    .disabled(idx + 1 >= policy.entries.count)
                    .accessibilityLabel(String(localized: "accounts.fallback.move_down", table: "Inbox"))
                }
                .padding(10)
                .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            }

            VStack(alignment: .leading, spacing: 8) {
                Text(String(localized: "accounts.fallback.triggers_title", table: "Inbox"))
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)

                Toggle(isOn: Binding(
                    get: { policy.onMacroQuota },
                    set: { value in
                        var next = policy
                        next.onMacroQuota = value
                        onUpdate(next)
                    }
                )) {
                    Text(String(localized: "accounts.fallback.trigger_macro_quota", table: "Inbox"))
                        .font(AkortTypography.body)
                        .foregroundStyle(AkortColor.ink)
                }
                .tint(AkortColor.primary)

                Toggle(isOn: Binding(
                    get: { policy.onModelError },
                    set: { value in
                        var next = policy
                        next.onModelError = value
                        onUpdate(next)
                    }
                )) {
                    Text(String(localized: "accounts.fallback.trigger_model_error", table: "Inbox"))
                        .font(AkortTypography.body)
                        .foregroundStyle(AkortColor.ink)
                }
                .tint(AkortColor.primary)

                Toggle(isOn: Binding(
                    get: { policy.onOfflineUseLocal },
                    set: { value in
                        var next = policy
                        next.onOfflineUseLocal = value
                        onUpdate(next)
                    }
                )) {
                    Text(String(localized: "accounts.fallback.trigger_offline_local", table: "Inbox"))
                        .font(AkortTypography.body)
                        .foregroundStyle(AkortColor.ink)
                }
                .tint(AkortColor.primary)

                if let outageSecs = policy.onProviderOutageAfterSecs {
                    Text(
                        InboxFormat.render(
                            String(localized: "accounts.fallback.outage_secs", table: "Inbox"),
                            ["secs": "\(outageSecs)"]
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                }
            }

            Text("accounts.failback_policy")
                .font(AkortTypography.sectionTitle)
                .foregroundStyle(AkortColor.ink)

            ForEach(FailbackPolicy.allCases) { option in
                Button {
                    var next = policy
                    next.failbackPolicy = option
                    onUpdate(next)
                } label: {
                    HStack {
                        Image(systemName: policy.failbackPolicy == option ? "largecircle.fill.circle" : "circle")
                            .foregroundStyle(policy.failbackPolicy == option ? AkortColor.primary : AkortColor.muted)
                        VStack(alignment: .leading, spacing: 2) {
                            Text(option.title)
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                            Text(option.subtitle)
                                .font(AkortTypography.metadata)
                                .foregroundStyle(AkortColor.muted)
                        }
                        Spacer()
                    }
                    .padding(10)
                    .frame(minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("failback.option.\(option.rawValue)")
            }

            HStack(spacing: 10) {
                Button("common.cancel", action: onCancel)
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .accessibilityIdentifier("fallback.cancel.button")

                Button("common.save") {
                    onSave(policy)
                }
                .disabled(!hasUnsavedChanges)
                .font(AkortTypography.sectionTitle)
                .foregroundStyle(hasUnsavedChanges ? AkortColor.onPrimary : AkortColor.muted)
                .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                .background(
                    hasUnsavedChanges ? AkortColor.primary : AkortColor.tray,
                    in: RoundedRectangle(cornerRadius: 12, style: .continuous)
                )
                .accessibilityIdentifier("fallback.save.button")
            }
        }
        .padding(14)
        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                .stroke(AkortColor.cardEdge, lineWidth: 1)
        )
    }
}
