import SwiftUI

private enum PairingInputMethod: String, CaseIterable, Identifiable {
    case qr
    case typed

    var id: String { rawValue }
}

internal struct ConnectPairingSection: View {
    @Bindable var store: AkortMobileStore
    let onOpenPairing: () -> Void

    @State private var relayHostTarget: PairedHostRecord?
    @State private var relayUrlInput: String = ""
    @State private var tunnelHostTarget: PairedHostRecord?
    @State private var tunnelEndpointInput: String = ""
    @State private var tunnelCidrsInput: String = ""
    @State private var tunnelRiskAcknowledged: Bool = false
    @State private var forgetHostTarget: PairedHostRecord?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack {
                Text(String(localized: "settings.connect.title", table: "Inbox"))
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Button(action: onOpenPairing) {
                    Text("settings.pair_machine")
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.onPrimary)
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                }
                .accessibilityIdentifier("settings.pair_machine.button")
            }

            if store.pairedHosts.isEmpty {
                Text(String(localized: "settings.connect.no_hosts", table: "Inbox"))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
            } else {
                ForEach(store.pairedHosts) { host in
                    PairedHostConnectCard(
                        host: host,
                        store: store,
                        onSelect: {
                            Task { await store.selectHost(envId: host.envId) }
                        },
                        onEnableRelay: {
                            relayUrlInput = host.modes.coordinationUrl ?? ""
                            relayHostTarget = host
                        },
                        onDisableRelay: {
                            Task { await store.disableCoordination(envId: host.envId) }
                        },
                        onEnableTunnel: {
                            tunnelEndpointInput = host.modes.publicEndpoint ?? ""
                            tunnelCidrsInput = host.modes.publicAllowedCidrs.joined(separator: ", ")
                            tunnelRiskAcknowledged = false
                            tunnelHostTarget = host
                        },
                        onDisableTunnel: {
                            Task { await store.disableDirectPublic(envId: host.envId) }
                        },
                        onMoveRoute: { index, offset in
                            var order = host.modes.order
                            let target = index + offset
                            guard order.indices.contains(index), order.indices.contains(target) else { return }
                            order.swapAt(index, target)
                            Task { await store.setRouteOrder(envId: host.envId, order: order) }
                        },
                        onRequestForget: {
                            forgetHostTarget = host
                        }
                    )
                }
            }
        }
        .sheet(item: $relayHostTarget) { host in
            VStack(alignment: .leading, spacing: 14) {
                Text(String(localized: "settings.connect.relay_sheet_title", table: "Inbox"))
                    .font(AkortTypography.navTitle)
                    .foregroundStyle(AkortColor.ink)
                Text(host.envId)
                    .font(AkortTypography.mono)
                    .foregroundStyle(AkortColor.accent)

                TextField(
                    String(localized: "settings.connect.relay_url_placeholder", table: "Inbox"),
                    text: $relayUrlInput
                )
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )
                .accessibilityIdentifier("settings.connect.relay_url_input")

                HStack(spacing: 10) {
                    Button("common.cancel") {
                        relayHostTarget = nil
                    }
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.ink)

                    Button(String(localized: "settings.connect.enable_relay", table: "Inbox")) {
                        let url = relayUrlInput.trimmingCharacters(in: .whitespacesAndNewlines)
                        Task { await store.enableCoordination(envId: host.envId, coordinationUrl: url) }
                        relayHostTarget = nil
                    }
                    .disabled(relayUrlInput.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.onPrimary)
                    .accessibilityIdentifier("settings.connect.relay_enable_submit")
                }
                Spacer()
            }
            .padding(AkortMetrics.sideGutter)
            .background(AkortColor.palette)
            .presentationDetents([.medium])
        }
        .sheet(item: $tunnelHostTarget) { host in
            VStack(alignment: .leading, spacing: 14) {
                Text(String(localized: "settings.connect.tunnel_sheet_title", table: "Inbox"))
                    .font(AkortTypography.navTitle)
                    .foregroundStyle(AkortColor.ink)
                Text(host.envId)
                    .font(AkortTypography.mono)
                    .foregroundStyle(AkortColor.accent)

                TextField(
                    String(localized: "settings.connect.tunnel_endpoint_placeholder", table: "Inbox"),
                    text: $tunnelEndpointInput
                )
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )
                .accessibilityIdentifier("settings.connect.tunnel_endpoint_input")

                TextField(
                    String(localized: "settings.connect.tunnel_cidrs_placeholder", table: "Inbox"),
                    text: $tunnelCidrsInput
                )
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )
                .accessibilityIdentifier("settings.connect.tunnel_cidrs_input")

                Toggle(isOn: $tunnelRiskAcknowledged) {
                    Text(String(localized: "settings.connect.tunnel_risk_ack", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.reconnect)
                }
                .tint(AkortColor.primary)
                .accessibilityIdentifier("settings.connect.tunnel_risk_toggle")

                HStack(spacing: 10) {
                    Button("common.cancel") {
                        tunnelHostTarget = nil
                    }
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.ink)

                    Button(String(localized: "settings.connect.enable_tunnel", table: "Inbox")) {
                        let endpoint = tunnelEndpointInput.trimmingCharacters(in: .whitespacesAndNewlines)
                        let cidrs = tunnelCidrsInput
                            .split(separator: ",")
                            .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                            .filter { !$0.isEmpty }
                        let ack = tunnelRiskAcknowledged
                        Task {
                            await store.enableDirectPublic(
                                envId: host.envId,
                                endpoint: endpoint,
                                allowedCidrs: cidrs,
                                riskAcknowledged: ack
                            )
                        }
                        tunnelHostTarget = nil
                    }
                    .disabled(
                        tunnelEndpointInput.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                            || tunnelCidrsInput.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                            || !tunnelRiskAcknowledged
                    )
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.onPrimary)
                    .accessibilityIdentifier("settings.connect.tunnel_enable_submit")
                }
                Spacer()
            }
            .padding(AkortMetrics.sideGutter)
            .background(AkortColor.palette)
            .presentationDetents([.medium, .large])
        }
        .confirmationDialog(
            String(localized: "settings.host.forget_confirm_title", table: "Inbox"),
            isPresented: Binding(
                get: { forgetHostTarget != nil },
                set: { if !$0 { forgetHostTarget = nil } }
            ),
            presenting: forgetHostTarget
        ) { host in
            Button(String(localized: "settings.host.forget_confirm_action", table: "Inbox"), role: .destructive) {
                let envId = host.envId
                Task { await store.forgetHost(envId: envId) }
                forgetHostTarget = nil
            }
            Button("common.cancel", role: .cancel) {
                forgetHostTarget = nil
            }
        } message: { host in
            Text(
                InboxFormat.render(
                    String(localized: "settings.host.forget_confirm_message", table: "Inbox"),
                    ["host": host.envId]
                )
            )
        }
    }
}

private struct PairedHostConnectCard: View {
    let host: PairedHostRecord
    @Bindable var store: AkortMobileStore
    let onSelect: () -> Void
    let onEnableRelay: () -> Void
    let onDisableRelay: () -> Void
    let onEnableTunnel: () -> Void
    let onDisableTunnel: () -> Void
    let onMoveRoute: (Int, Int) -> Void
    let onRequestForget: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text(host.envId)
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    if let address = host.address, !address.isEmpty {
                        Text(address)
                            .font(AkortTypography.mono)
                            .foregroundStyle(AkortColor.muted)
                    }
                }
                Spacer()
                Text(InboxFormat.localizedHostStatus(host.status))
                    .font(AkortTypography.badge)
                    .foregroundStyle(host.status == .ready ? AkortColor.stateRunning : AkortColor.reconnect)
            }

            VStack(alignment: .leading, spacing: 8) {
                routeModeRow(
                    title: InboxFormat.localizedRouteMode(.direct),
                    detail: host.modes.directEndpoint ?? host.address ?? String(localized: "settings.connect.not_configured", table: "Inbox"),
                    isActive: host.modes.directEndpoint != nil || host.address != nil,
                    actionTitle: nil,
                    isDestructive: false,
                    identifier: "settings.connect.direct.\(host.envId)",
                    action: nil
                )

                routeModeRow(
                    title: InboxFormat.localizedRouteMode(.coordination),
                    detail: host.modes.coordinationUrl ?? String(localized: "settings.connect.not_configured", table: "Inbox"),
                    isActive: host.modes.coordinationUrl != nil,
                    actionTitle: host.modes.coordinationUrl == nil
                        ? String(localized: "settings.connect.enable", table: "Inbox")
                        : String(localized: "settings.connect.disable", table: "Inbox"),
                    isDestructive: host.modes.coordinationUrl != nil,
                    identifier: "settings.connect.relay.\(host.envId)",
                    action: host.modes.coordinationUrl == nil ? onEnableRelay : onDisableRelay
                )

                routeModeRow(
                    title: InboxFormat.localizedRouteMode(.directPublic),
                    detail: host.modes.publicEndpoint ?? String(localized: "settings.connect.not_configured", table: "Inbox"),
                    isActive: host.modes.publicEndpoint != nil,
                    actionTitle: host.modes.publicEndpoint == nil
                        ? String(localized: "settings.connect.enable", table: "Inbox")
                        : String(localized: "settings.connect.disable", table: "Inbox"),
                    isDestructive: host.modes.publicEndpoint != nil,
                    identifier: "settings.connect.tunnel.\(host.envId)",
                    action: host.modes.publicEndpoint == nil ? onEnableTunnel : onDisableTunnel
                )

                if !host.modes.publicAllowedCidrs.isEmpty {
                    Text(
                        InboxFormat.render(
                            String(localized: "settings.connect.cidrs_summary", table: "Inbox"),
                            ["cidrs": host.modes.publicAllowedCidrs.joined(separator: ", ")]
                        )
                    )
                    .font(AkortTypography.mono)
                    .foregroundStyle(host.modes.publicAllowsAnyAddress ? AkortColor.danger : AkortColor.tertiary)
                }

                if host.modes.publicAllowsAnyAddress {
                    Text(String(localized: "settings.connect.any_address_warning", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.danger)
                }
            }
            .padding(10)
            .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))

            if !host.modes.order.isEmpty {
                VStack(alignment: .leading, spacing: 6) {
                    Text(String(localized: "settings.connect.route_order", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)

                    ForEach(Array(host.modes.order.enumerated()), id: \.offset) { idx, mode in
                        HStack(spacing: 8) {
                            Text("\(idx + 1). \(InboxFormat.localizedRouteMode(mode))")
                                .font(AkortTypography.metadata)
                                .foregroundStyle(AkortColor.ink)
                            Spacer()
                            Button {
                                onMoveRoute(idx, -1)
                            } label: {
                                Image(systemName: "arrow.up")
                                    .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                            }
                            .disabled(idx == 0)
                            .accessibilityLabel(String(localized: "settings.connect.move_route_up", table: "Inbox"))

                            Button {
                                onMoveRoute(idx, 1)
                            } label: {
                                Image(systemName: "arrow.down")
                                    .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                            }
                            .disabled(idx + 1 >= host.modes.order.count)
                            .accessibilityLabel(String(localized: "settings.connect.move_route_down", table: "Inbox"))
                        }
                    }
                }
            }

            if !host.modes.hops.isEmpty {
                VStack(alignment: .leading, spacing: 4) {
                    Text(String(localized: "settings.connect.route_hops", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                    ForEach(Array(host.modes.hops.enumerated()), id: \.offset) { _, hop in
                        Text("\(InboxFormat.localizedRouteKind(hop.kind)) · \(hop.endpoint)")
                            .font(AkortTypography.mono)
                            .foregroundStyle(AkortColor.tertiary)
                    }
                }
            }

            if host.hasRetiredIntents {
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
                        buttonIdentifier: "settings.host.retired_discard.\(host.envId)"
                    )
                }
                .padding(10)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
            }

            HStack(spacing: 8) {
                Button(action: onSelect) {
                    Text(String(localized: "settings.host.switch", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                .accessibilityIdentifier("settings.host.switch.\(host.envId)")

                Spacer()

                Button(action: onRequestForget) {
                    Text(String(localized: "settings.host.forget", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.danger)
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                .accessibilityIdentifier("settings.host.forget.\(host.envId)")
            }
        }
        .padding(14)
        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                .stroke(AkortColor.cardEdge, lineWidth: 1)
        )
        .accessibilityIdentifier("settings.paired_host.\(host.envId)")
    }

    @ViewBuilder
    private func routeModeRow(
        title: String,
        detail: String,
        isActive: Bool,
        actionTitle: String?,
        isDestructive: Bool,
        identifier: String,
        action: (() -> Void)?
    ) -> some View {
        HStack(spacing: 8) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 6) {
                    Circle()
                        .fill(isActive ? AkortColor.stateRunning : AkortColor.disabled)
                        .frame(width: 7, height: 7)
                    Text(title)
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.ink)
                }
                Text(detail)
                    .font(AkortTypography.mono)
                    .foregroundStyle(AkortColor.muted)
            }
            Spacer()
            if let actionTitle, let action {
                Button(action: action) {
                    Text(actionTitle)
                        .font(AkortTypography.badge)
                        .foregroundStyle(isDestructive ? AkortColor.danger : AkortColor.accent)
                        .padding(.horizontal, 10)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                .accessibilityIdentifier(identifier)
            }
        }
    }
}

internal struct PairingFlowSheet: View {
    @Bindable var store: AkortMobileStore
    let onDismiss: () -> Void

    @State private var method: PairingInputMethod = .qr
    @State private var qrPayload: String = ""
    @State private var addressInput: String = ""
    @State private var pairingCode: String = ""

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 14) {
                Text("settings.pair_manual_title")
                    .font(AkortTypography.navTitle)
                    .foregroundStyle(AkortColor.ink)

                if let errorMessage = store.lastBridgeError, !errorMessage.isEmpty {
                    HStack(spacing: 8) {
                        Image(systemName: "exclamationmark.triangle.fill")
                            .foregroundStyle(AkortColor.stateFailed)
                        Text(errorMessage)
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.ink)
                        Spacer()
                    }
                    .padding(10)
                    .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .accessibilityIdentifier("settings.pairing.error")
                }

                if let pending = store.pendingPairing {
                    VStack(alignment: .leading, spacing: 10) {
                        Text(String(localized: "settings.pairing.verify_title", table: "Inbox"))
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.ink)

                        if pending.originKeyChanged {
                            Text(String(localized: "settings.pairing.origin_key_changed", table: "Inbox"))
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.danger)
                                .padding(10)
                                .frame(maxWidth: .infinity, alignment: .leading)
                                .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        }

                        if pending.replacesExisting {
                            Text(String(localized: "settings.pairing.replaces_existing", table: "Inbox"))
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.reconnect)
                        }

                        VStack(alignment: .leading, spacing: 6) {
                            fingerprintRow(
                                label: String(localized: "settings.pairing.host_id", table: "Inbox"),
                                value: pending.envId
                            )
                            if let address = pending.address, !address.isEmpty {
                                fingerprintRow(
                                    label: String(localized: "settings.pairing.address_label", table: "Inbox"),
                                    value: address
                                )
                            }
                            fingerprintRow(
                                label: String(localized: "settings.pairing.origin_fp", table: "Inbox"),
                                value: pending.originFingerprint
                            )
                            fingerprintRow(
                                label: String(localized: "settings.pairing.device_fp", table: "Inbox"),
                                value: pending.deviceFingerprint
                            )
                            if let spki = pending.spkiFingerprint {
                                fingerprintRow(
                                    label: String(localized: "settings.pairing.spki_fp", table: "Inbox"),
                                    value: spki
                                )
                            }
                            if !pending.grantedScopes.isEmpty {
                                fingerprintRow(
                                    label: String(localized: "settings.pairing.scopes", table: "Inbox"),
                                    value: pending.grantedScopes.joined(separator: ", ")
                                )
                            }
                        }
                        .padding(12)
                        .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))

                        HStack(spacing: 10) {
                            Button(String(localized: "settings.pairing.reject", table: "Inbox")) {
                                Task { await store.rejectPairing(pendingId: pending.pendingId) }
                            }
                            .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                            .foregroundStyle(AkortColor.danger)
                            .accessibilityIdentifier("settings.pairing.reject")

                            Button(String(localized: "settings.pairing.confirm_trust", table: "Inbox")) {
                                Task {
                                    await store.confirmPairing(pendingId: pending.pendingId)
                                    if store.pendingPairing == nil {
                                        onDismiss()
                                    }
                                }
                            }
                            .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                            .foregroundStyle(AkortColor.onPrimary)
                            .accessibilityIdentifier("settings.pairing.confirm")
                        }
                    }
                    .accessibilityIdentifier("settings.pairing.pending")
                } else {
                    Text("settings.pair_manual_hint")
                        .font(AkortTypography.body)
                        .foregroundStyle(AkortColor.muted)

                    Picker(String(localized: "settings.pairing.method_label", table: "Inbox"), selection: $method) {
                        Text(String(localized: "settings.pairing.method_qr", table: "Inbox"))
                            .tag(PairingInputMethod.qr)
                        Text(String(localized: "settings.pairing.method_code", table: "Inbox"))
                            .tag(PairingInputMethod.typed)
                    }
                    .pickerStyle(.segmented)
                    .accessibilityIdentifier("settings.pairing.method_picker")

                    if method == .qr {
                        Text(String(localized: "settings.pairing.qr_hint", table: "Inbox"))
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)

                        TextField(
                            String(localized: "settings.pairing.qr_placeholder", table: "Inbox"),
                            text: $qrPayload
                        )
                        .font(AkortTypography.mono)
                        .foregroundStyle(AkortColor.ink)
                        .padding(12)
                        .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .stroke(AkortColor.inputEdge, lineWidth: 1)
                        )
                        .accessibilityIdentifier("settings.pairing.qr_input")

                        TextField(
                            String(localized: "settings.pairing.optional_address_placeholder", table: "Inbox"),
                            text: $addressInput
                        )
                        .font(AkortTypography.mono)
                        .foregroundStyle(AkortColor.ink)
                        .padding(12)
                        .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .stroke(AkortColor.inputEdge, lineWidth: 1)
                        )
                        .accessibilityIdentifier("settings.pairing.address_input")
                    } else {
                        TextField(
                            String(localized: "settings.pairing.address_placeholder", table: "Inbox"),
                            text: $addressInput
                        )
                        .font(AkortTypography.mono)
                        .foregroundStyle(AkortColor.ink)
                        .padding(12)
                        .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .stroke(AkortColor.inputEdge, lineWidth: 1)
                        )
                        .accessibilityIdentifier("settings.pairing.address_input")

                        TextField(
                            String(localized: "settings.pairing.code_placeholder", table: "Inbox"),
                            text: $pairingCode
                        )
                        .font(AkortTypography.mono)
                        .foregroundStyle(AkortColor.ink)
                        .padding(12)
                        .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: 12, style: .continuous)
                                .stroke(AkortColor.inputEdge, lineWidth: 1)
                        )
                        .accessibilityIdentifier("settings.pairing.code_input")
                    }

                    HStack(spacing: 10) {
                        Button("common.cancel") {
                            qrPayload = ""
                            addressInput = ""
                            pairingCode = ""
                            onDismiss()
                        }
                        .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        .foregroundStyle(AkortColor.ink)

                        Button("settings.pair_confirm") {
                            let qr = qrPayload.trimmingCharacters(in: .whitespacesAndNewlines)
                            let addr = addressInput.trimmingCharacters(in: .whitespacesAndNewlines)
                            let code = pairingCode.trimmingCharacters(in: .whitespacesAndNewlines)
                            Task {
                                if method == .qr {
                                    await store.beginPairingQr(qrText: qr, address: addr)
                                } else {
                                    await store.beginPairingTyped(address: addr, code: code)
                                }
                            }
                        }
                        .disabled(
                            method == .qr
                                ? qrPayload.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                : (addressInput.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
                                    || pairingCode.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                        )
                        .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                        .foregroundStyle(AkortColor.onPrimary)
                        .accessibilityIdentifier("settings.pairing.begin")
                    }
                }
            }
            .padding(AkortMetrics.sideGutter)
        }
        .background(AkortColor.palette)
        .presentationDetents([.medium, .large])
    }

    private func fingerprintRow(label: String, value: String) -> some View {
        HStack {
            Text(label)
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.muted)
            Spacer()
            Text(value)
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.ink)
        }
    }
}

internal struct DaemonUpdateSection: View {
    @Bindable var store: AkortMobileStore

    @State private var selectedTarget: UpdateApplyTarget = .daemon
    @State private var selectedDrainMode: UpdateDrainMode = .waitActiveTurns
    @State private var isPolicySheetPresented: Bool = false
    @State private var draftAutoCheck: Bool = true
    @State private var draftAutoStage: Bool = false
    @State private var draftChannel: UpdateChannel = .stable

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text(String(localized: "settings.update.title", table: "Inbox"))
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Button {
                    Task { await store.checkForUpdate() }
                } label: {
                    Text(String(localized: "settings.update.check", table: "Inbox"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 10)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                .accessibilityIdentifier("settings.update.check")
            }

            if let status = store.updateStatus {
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        Text(
                            InboxFormat.render(
                                String(localized: "settings.update.current_version", table: "Inbox"),
                                [
                                    "version": status.currentVersion,
                                    "sha": status.currentSourceSha
                                ]
                            )
                        )
                        .font(AkortTypography.mono)
                        .foregroundStyle(AkortColor.ink)
                        Spacer()
                        Text(InboxFormat.localizedUpdatePhase(status.phase))
                            .font(AkortTypography.badge)
                            .foregroundStyle(phaseColor(status.phase))
                    }

                    if let lastError = status.lastError, !lastError.isEmpty {
                        Text(lastError)
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.danger)
                    }

                    if let progress = status.progress, progress.totalBytes > 0 {
                        let fraction = InboxFormat.clampFraction(Double(progress.downloadedBytes) / Double(progress.totalBytes))
                        VStack(alignment: .leading, spacing: 4) {
                            Text(
                                InboxFormat.render(
                                    String(localized: "settings.update.download_progress", table: "Inbox"),
                                    [
                                        "done": InboxFormat.formatBytes(progress.downloadedBytes),
                                        "total": InboxFormat.formatBytes(progress.totalBytes)
                                    ]
                                )
                            )
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)

                            GeometryReader { geo in
                                ZStack(alignment: .leading) {
                                    RoundedRectangle(cornerRadius: 4, style: .continuous).fill(AkortColor.bg)
                                    RoundedRectangle(cornerRadius: 4, style: .continuous)
                                        .fill(AkortColor.stateRunning)
                                        .frame(width: max(0, geo.size.width * fraction))
                                }
                            }
                            .frame(height: 6)
                        }
                    }

                    if let candidate = status.staged ?? status.available {
                        VStack(alignment: .leading, spacing: 4) {
                            Text(
                                InboxFormat.render(
                                    String(localized: "settings.update.candidate_header", table: "Inbox"),
                                    [
                                        "version": candidate.version,
                                        "size": InboxFormat.formatBytes(candidate.sizeBytes)
                                    ]
                                )
                            )
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.ink)
                            Text(candidate.changelog)
                                .font(AkortTypography.metadata)
                                .foregroundStyle(AkortColor.body)
                        }
                        .padding(10)
                        .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    }

                    if status.staged != nil {
                        Picker(String(localized: "settings.update.target_label", table: "Inbox"), selection: $selectedTarget) {
                            Text(InboxFormat.localizedApplyTarget(.daemon)).tag(UpdateApplyTarget.daemon)
                            Text(InboxFormat.localizedApplyTarget(.desktopOnly)).tag(UpdateApplyTarget.desktopOnly)
                        }
                        .pickerStyle(.segmented)

                        Picker(String(localized: "settings.update.drain_label", table: "Inbox"), selection: $selectedDrainMode) {
                            Text(InboxFormat.localizedDrainMode(.waitActiveTurns)).tag(UpdateDrainMode.waitActiveTurns)
                            Text(InboxFormat.localizedDrainMode(.hibernateNow)).tag(UpdateDrainMode.hibernateNow)
                        }
                        .pickerStyle(.segmented)
                    }

                    HStack(spacing: 8) {
                        if let available = status.available, status.staged == nil {
                            Button {
                                Task { await store.stageUpdate(version: available.version) }
                            } label: {
                                Text(String(localized: "settings.update.stage", table: "Inbox"))
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.ink)
                                    .padding(.horizontal, 10)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                            .accessibilityIdentifier("settings.update.stage")
                        }

                        if let staged = status.staged {
                            Button {
                                let target = selectedTarget
                                let drain = selectedDrainMode
                                let grace = status.policy?.drainGraceSecs
                                Task {
                                    await store.applyUpdate(
                                        version: staged.version,
                                        target: target,
                                        drainMode: drain,
                                        graceSecs: grace
                                    )
                                }
                            } label: {
                                Text(String(localized: "settings.update.apply", table: "Inbox"))
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.ink)
                                    .padding(.horizontal, 10)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                            .accessibilityIdentifier("settings.update.apply")
                        }

                        if status.phase == .staging || status.phase == .staged || status.phase == .draining || status.phase == .applying {
                            Button {
                                let version = status.staged?.version ?? status.available?.version
                                Task { await store.cancelUpdate(version: version) }
                            } label: {
                                Text(String(localized: "settings.update.cancel", table: "Inbox"))
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.danger)
                                    .padding(.horizontal, 10)
                                    .frame(minHeight: AkortMetrics.minHitTarget)
                                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                            .accessibilityIdentifier("settings.update.cancel")
                        }

                        Spacer()

                        Button {
                            let graceSecs = store.composerDraft(DraftKeys.updateGraceSecs)
                            store.prefillDraft(graceSecs, with: "\(status.policy?.drainGraceSecs ?? 60)")
                            if let policy = status.policy {
                                draftAutoCheck = policy.autoCheck
                                draftAutoStage = policy.autoStage
                                draftChannel = policy.channel
                            }
                            isPolicySheetPresented = true
                        } label: {
                            Text(String(localized: "settings.update.policy_button", table: "Inbox"))
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.accent)
                                .padding(.horizontal, 10)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                                .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                        }
                        .accessibilityIdentifier("settings.update.policy")
                    }
                }
                .padding(14)
                .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                        .stroke(AkortColor.cardEdge, lineWidth: 1)
                )
            } else {
                Text(String(localized: "settings.update.unavailable", table: "Inbox"))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
            }
        }
        .accessibilityIdentifier("settings.update.section")
        .onChange(of: store.composerEnvironmentId) { isPolicySheetPresented = false }
        .sheet(isPresented: $isPolicySheetPresented) {
            let graceSecs = store.composerDraft(DraftKeys.updateGraceSecs)
            VStack(alignment: .leading, spacing: 14) {
                Text(String(localized: "settings.update.policy_sheet_title", table: "Inbox"))
                    .font(AkortTypography.navTitle)
                    .foregroundStyle(AkortColor.ink)

                Toggle(isOn: $draftAutoCheck) {
                    Text(String(localized: "settings.update.policy_auto_check", table: "Inbox"))
                        .font(AkortTypography.body)
                        .foregroundStyle(AkortColor.ink)
                }
                .tint(AkortColor.primary)

                Toggle(isOn: $draftAutoStage) {
                    Text(String(localized: "settings.update.policy_auto_stage", table: "Inbox"))
                        .font(AkortTypography.body)
                        .foregroundStyle(AkortColor.ink)
                }
                .tint(AkortColor.primary)

                Picker(String(localized: "settings.update.policy_channel", table: "Inbox"), selection: $draftChannel) {
                    Text(InboxFormat.localizedUpdateChannel(.stable)).tag(UpdateChannel.stable)
                    Text(InboxFormat.localizedUpdateChannel(.beta)).tag(UpdateChannel.beta)
                }
                .pickerStyle(.segmented)

                TextField(
                    String(localized: "settings.update.policy_grace_placeholder", table: "Inbox"),
                    text: store.draftBinding(graceSecs.token)
                )
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.ink)
                .padding(12)
                .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: 10, style: .continuous)
                        .stroke(AkortColor.inputEdge, lineWidth: 1)
                )

                HStack(spacing: 10) {
                    Button("common.cancel") {
                        store.discardDrafts([graceSecs.token])
                        isPolicySheetPresented = false
                    }
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.ink)

                    Button("common.save") {
                        let (autoCheck, autoStage, channel) = (draftAutoCheck, draftAutoStage, draftChannel)
                        let manifestUrl = store.updateStatus?.policy?.manifestUrl
                        store.submitDrafts([graceSecs.token]) { texts in
                            await store.saveUpdatePolicy(
                                UpdatePolicyRecord(
                                    autoCheck: autoCheck,
                                    autoStage: autoStage,
                                    channel: channel,
                                    drainGraceSecs: UInt32(texts[0]) ?? 60,
                                    manifestUrl: manifestUrl
                                )
                            )
                        }
                        isPolicySheetPresented = false
                    }
                    .frame(maxWidth: .infinity, minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
                    .foregroundStyle(AkortColor.onPrimary)
                    .accessibilityIdentifier("settings.update.policy_save")
                }
                Spacer()
            }
            .padding(AkortMetrics.sideGutter)
            .background(AkortColor.palette)
            .presentationDetents([.medium])
        }
    }

    private func phaseColor(_ phase: UpdatePhase) -> Color {
        switch phase {
        case .idle: AkortColor.stateDone
        case .checking, .staging, .draining, .applying: AkortColor.stateWaiting
        case .available, .staged: AkortColor.stateRunning
        case .rolledBack: AkortColor.reconnect
        case .failed: AkortColor.danger
        }
    }
}
