import SwiftUI

internal struct QuotaWindowBarView: View {
    let windowTitle: String
    let window: QuotaWindowRecord?
    let identifier: String

    private var fillColor: Color {
        guard let window else { return AkortColor.disabled }
        let used = InboxFormat.clampFraction(window.usedFraction)
        if used >= 0.9 { return AkortColor.stateFailed }
        if used >= 0.75 { return AkortColor.reconnect }
        return AkortColor.stateRunning
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text(windowTitle)
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.muted)
                Spacer()
                if let window {
                    Text(
                        InboxFormat.render(
                            String(localized: "accounts.quota.used_remaining", table: "Inbox"),
                            [
                                "used": InboxFormat.percentString(window.usedFraction),
                                "remaining": "\(InboxFormat.remainingPercent(window.usedFraction))%"
                            ]
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.ink)
                } else {
                    Text(String(localized: "accounts.quota.unknown", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.tertiary)
                }
            }

            GeometryReader { geometry in
                let fraction = window.map { InboxFormat.clampFraction($0.usedFraction) } ?? 0.0
                ZStack(alignment: .leading) {
                    RoundedRectangle(cornerRadius: 4, style: .continuous)
                        .fill(AkortColor.bg)
                    RoundedRectangle(cornerRadius: 4, style: .continuous)
                        .fill(fillColor)
                        .frame(width: max(0, geometry.size.width * fraction))
                }
            }
            .frame(height: 8)

            if let resetMs = window?.resetsAtMs {
                Text(
                    InboxFormat.render(
                        String(localized: "accounts.quota.resets_at", table: "Inbox"),
                        ["time": InboxFormat.formatTimestampMs(resetMs)]
                    )
                )
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.tertiary)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityIdentifier(identifier)
    }
}

internal struct AccountSourcePoolCard: View {
    let source: AccountSourceRecord
    let canMoveUp: Bool
    let canMoveDown: Bool
    let onToggleEnabled: (Bool) -> Void
    let onMoveUp: () -> Void
    let onMoveDown: () -> Void
    let onEdit: () -> Void
    let onRequestRemove: () -> Void

    private var statusBadgeText: String {
        if !source.enabled {
            return String(localized: "accounts.source.state_disabled", table: "Inbox")
        }
        if source.inCooldown == true {
            return String(localized: "accounts.source.state_cooldown", table: "Inbox")
        }
        if let status = source.accountStatus {
            return status.displayName
        }
        return String(localized: "accounts.source.state_enabled", table: "Inbox")
    }

    private var statusBadgeColor: Color {
        if !source.enabled { return AkortColor.disabled }
        if source.inCooldown == true { return AkortColor.reconnect }
        if source.accountStatus == .active || source.accountStatus == nil {
            return AkortColor.stateRunning
        }
        return AkortColor.reconnect
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                VStack(alignment: .leading, spacing: 2) {
                    Text("\(source.harnessKey) · \(source.label)")
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Text(
                        InboxFormat.render(
                            String(localized: "accounts.source.meta", table: "Inbox"),
                            [
                                "kind": InboxFormat.localizedAccountSourceKind(source.kind),
                                "priority": "\(source.priority + 1)",
                                "owner": InboxFormat.localizedRefreshOwner(source.refreshOwner)
                            ]
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                }
                Spacer()
                Text(statusBadgeText)
                    .font(AkortTypography.badge)
                    .foregroundStyle(statusBadgeColor)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            }

            HStack(spacing: 12) {
                Text(
                    InboxFormat.render(
                        String(localized: "accounts.source.pins_gen", table: "Inbox"),
                        [
                            "pins": "\(source.activePins)",
                            "gen": "\(source.generation)",
                            "rev": "\(source.revision)"
                        ]
                    )
                )
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.body)

                if source.inCooldown == true {
                    Text(String(localized: "accounts.source.cooldown_active", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.reconnect)
                }
            }

            if let baseUrl = source.baseUrl, !baseUrl.isEmpty {
                Text(baseUrl)
                    .font(AkortTypography.mono)
                    .foregroundStyle(AkortColor.tertiary)
            }

            QuotaWindowBarView(
                windowTitle: String(localized: "accounts.quota.window_5h", table: "Inbox"),
                window: source.window5h,
                identifier: "account.source.quota5h.\(source.id)"
            )

            QuotaWindowBarView(
                windowTitle: String(localized: "accounts.quota.window_7d", table: "Inbox"),
                window: source.window7d,
                identifier: "account.source.quota7d.\(source.id)"
            )

            HStack(spacing: 8) {
                Button {
                    onToggleEnabled(!source.enabled)
                } label: {
                    Text(
                        source.enabled
                            ? String(localized: "accounts.source.disable", table: "Inbox")
                            : String(localized: "accounts.source.enable", table: "Inbox")
                    )
                    .font(AkortTypography.badge)
                    .foregroundStyle(source.enabled ? AkortColor.reconnect : AkortColor.stateRunning)
                    .padding(.horizontal, 10)
                    .frame(minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                .accessibilityIdentifier("account.source.toggle.\(source.id)")

                Button {
                    onEdit()
                } label: {
                    Text(String(localized: "accounts.source.edit", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 10)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                .accessibilityIdentifier("account.source.edit.\(source.id)")

                Button {
                    onRequestRemove()
                } label: {
                    Text(String(localized: "accounts.source.remove", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.danger)
                        .padding(.horizontal, 10)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                .accessibilityIdentifier("account.source.remove.\(source.id)")

                Spacer()

                Button(action: onMoveUp) {
                    Image(systemName: "arrow.up")
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }
                .disabled(!canMoveUp)
                .accessibilityLabel(String(localized: "accounts.source.move_up", table: "Inbox"))
                .accessibilityIdentifier("account.source.up.\(source.id)")

                Button(action: onMoveDown) {
                    Image(systemName: "arrow.down")
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }
                .disabled(!canMoveDown)
                .accessibilityLabel(String(localized: "accounts.source.move_down", table: "Inbox"))
                .accessibilityIdentifier("account.source.down.\(source.id)")
            }
        }
        .padding(14)
        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                .stroke(AkortColor.cardEdge, lineWidth: 1)
        )
        .accessibilityIdentifier("account.source.\(source.id)")
    }
}

internal struct AccountSourceEditorSheet: View {
    let existing: AccountSourceRecord?
    let nextPriority: UInt32
    let onCancel: () -> Void
    let onSubmit: (AccountSourceInput) -> Void

    @State private var harnessKey: String
    @State private var label: String
    @State private var kind: AccountSourceKind
    @State private var refreshOwner: AccountRefreshOwner
    @State private var baseUrl: String
    @State private var upstreamIdentity: String
    @State private var enabled: Bool

    init(
        existing: AccountSourceRecord?,
        nextPriority: UInt32,
        onCancel: @escaping () -> Void,
        onSubmit: @escaping (AccountSourceInput) -> Void
    ) {
        self.existing = existing
        self.nextPriority = nextPriority
        self.onCancel = onCancel
        self.onSubmit = onSubmit
        _harnessKey = State(initialValue: existing?.harnessKey ?? "claude")
        _label = State(initialValue: existing?.label ?? "")
        _kind = State(initialValue: existing?.kind ?? .cliProxy)
        _refreshOwner = State(initialValue: existing?.refreshOwner ?? .cliProxy)
        _baseUrl = State(initialValue: existing?.baseUrl ?? "")
        _upstreamIdentity = State(initialValue: existing?.upstreamIdentity ?? "")
        _enabled = State(initialValue: existing?.enabled ?? true)
    }

    private var canSubmit: Bool {
        !harnessKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
            && !label.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                Text(
                    existing == nil
                        ? String(localized: "accounts.editor.add_title", table: "Inbox")
                        : String(localized: "accounts.editor.edit_title", table: "Inbox")
                )
                .font(AkortTypography.navTitle)
                .foregroundStyle(AkortColor.ink)

                VStack(alignment: .leading, spacing: 6) {
                    Text(String(localized: "accounts.editor.harness_label", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    TextField(
                        String(localized: "accounts.editor.harness_placeholder", table: "Inbox"),
                        text: $harnessKey
                    )
                    .font(AkortTypography.editable)
                    .foregroundStyle(AkortColor.ink)
                    .padding(12)
                    .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .stroke(AkortColor.inputEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("accounts.editor.harness")
                }

                VStack(alignment: .leading, spacing: 6) {
                    Text(String(localized: "accounts.editor.label_title", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    TextField(
                        String(localized: "accounts.editor.label_placeholder", table: "Inbox"),
                        text: $label
                    )
                    .font(AkortTypography.editable)
                    .foregroundStyle(AkortColor.ink)
                    .padding(12)
                    .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .stroke(AkortColor.inputEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("accounts.editor.label")
                }

                VStack(alignment: .leading, spacing: 6) {
                    Text(String(localized: "accounts.editor.kind_label", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    Picker(String(localized: "accounts.editor.kind_label", table: "Inbox"), selection: $kind) {
                        Text(InboxFormat.localizedAccountSourceKind(.local)).tag(AccountSourceKind.local)
                        Text(InboxFormat.localizedAccountSourceKind(.cliProxy)).tag(AccountSourceKind.cliProxy)
                        Text(InboxFormat.localizedAccountSourceKind(.custom)).tag(AccountSourceKind.custom)
                    }
                    .pickerStyle(.segmented)
                }

                VStack(alignment: .leading, spacing: 6) {
                    Text(String(localized: "accounts.editor.refresh_owner_label", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    Picker(String(localized: "accounts.editor.refresh_owner_label", table: "Inbox"), selection: $refreshOwner) {
                        Text(InboxFormat.localizedRefreshOwner(.localHarness)).tag(AccountRefreshOwner.localHarness)
                        Text(InboxFormat.localizedRefreshOwner(.cliProxy)).tag(AccountRefreshOwner.cliProxy)
                        Text(InboxFormat.localizedRefreshOwner(.none)).tag(AccountRefreshOwner.none)
                    }
                    .pickerStyle(.segmented)
                }

                VStack(alignment: .leading, spacing: 6) {
                    Text(String(localized: "accounts.editor.base_url_label", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    TextField(
                        String(localized: "accounts.editor.base_url_placeholder", table: "Inbox"),
                        text: $baseUrl
                    )
                    .font(AkortTypography.mono)
                    .foregroundStyle(AkortColor.ink)
                    .padding(12)
                    .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .stroke(AkortColor.inputEdge, lineWidth: 1)
                    )
                }

                VStack(alignment: .leading, spacing: 6) {
                    Text(String(localized: "accounts.editor.upstream_label", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    TextField(
                        String(localized: "accounts.editor.upstream_placeholder", table: "Inbox"),
                        text: $upstreamIdentity
                    )
                    .font(AkortTypography.mono)
                    .foregroundStyle(AkortColor.ink)
                    .padding(12)
                    .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .stroke(AkortColor.inputEdge, lineWidth: 1)
                    )
                }

                Toggle(isOn: $enabled) {
                    Text(String(localized: "accounts.editor.enabled_toggle", table: "Inbox"))
                        .font(AkortTypography.body)
                        .foregroundStyle(AkortColor.ink)
                }
                .tint(AkortColor.primary)

                HStack(spacing: 10) {
                    Button("common.cancel", action: onCancel)
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                        .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))

                    Button("common.save") {
                        let trimmedUrl = baseUrl.trimmingCharacters(in: .whitespacesAndNewlines)
                        let input = AccountSourceInput(
                            id: existing?.id,
                            revision: existing?.revision ?? 0,
                            kind: kind,
                            harnessKey: harnessKey.trimmingCharacters(in: .whitespacesAndNewlines),
                            label: label.trimmingCharacters(in: .whitespacesAndNewlines),
                            priority: existing?.priority ?? nextPriority,
                            enabled: enabled,
                            baseUrl: trimmedUrl.isEmpty ? nil : trimmedUrl,
                            secretRef: existing?.secretRef,
                            upstreamIdentity: upstreamIdentity.trimmingCharacters(in: .whitespacesAndNewlines),
                            refreshOwner: refreshOwner,
                            homePath: existing?.homePath,
                            generation: existing?.generation ?? 0
                        )
                        onSubmit(input)
                    }
                    .disabled(!canSubmit)
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.onPrimary)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .accessibilityIdentifier("accounts.editor.save")
                }
            }
            .padding(AkortMetrics.sideGutter)
        }
        .background(AkortColor.palette)
        .presentationDetents([.large])
    }
}
