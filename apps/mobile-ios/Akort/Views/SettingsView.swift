import SwiftUI

public struct HarnessCapabilityEntry: Equatable, Identifiable, Sendable {
    public let index: Int
    public let column: String
    public let support: CapabilitySupport

    public var id: Int { index }

    public init(index: Int, column: String, support: CapabilitySupport) {
        self.index = index
        self.column = column
        self.support = support
    }
}

public struct SettingsView: View {
    @Bindable public var store: AkortMobileStore

    @State private var isPairingSheetPresented: Bool = false
    @State private var revokeHostTarget: PairedHostRecord?
    @State private var revokeDeviceTarget: PairedDeviceRecord?
    @State private var revokingDeviceId: String?
    @State private var revokeDeviceError: String?

    public init(store: AkortMobileStore) {
        self.store = store
    }

    public nonisolated static func capabilityEntries(for row: HarnessCapabilityRow) -> [HarnessCapabilityEntry] {
        HarnessCapabilityRow.allOrderedColumns.enumerated().map { index, column in
            let support = index < row.fields.count ? row.fields[index] : .unknown
            return HarnessCapabilityEntry(index: index, column: column, support: support)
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
                    .accessibilityIdentifier("settings.error.banner")
                }

                NavigationLink {
                    AccountsView(store: store)
                } label: {
                    HStack {
                        VStack(alignment: .leading, spacing: 4) {
                            Text("settings.routing_accounts")
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                            Text("settings.routing_accounts_subtitle")
                                .font(AkortTypography.metadata)
                                .foregroundStyle(AkortColor.muted)
                        }
                        Spacer()
                        Image(systemName: "chevron.right")
                            .foregroundStyle(AkortColor.muted)
                    }
                    .padding(14)
                    .frame(minHeight: AkortMetrics.minHitTarget)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(AkortColor.cardEdge, lineWidth: 1)
                    )
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("settings.routing_accounts.link")

                ConnectPairingSection(store: store) {
                    isPairingSheetPresented = true
                }

                Text("settings.environments")
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)

                ForEach(store.machines) { machine in
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Text(machine.name)
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                            Text(machine.transport.rawValue)
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.accent)
                            Spacer()
                            Text(
                                InboxFormat.render(
                                    String(localized: "settings.machine.latency_ms", table: "Inbox"),
                                    ["ms": "\(machine.latencyMs)"]
                                )
                            )
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                        }

                        Text(
                            InboxFormat.render(
                                String(localized: "settings.machine.load_summary", table: "Inbox"),
                                [
                                    "load": machine.loadSummary,
                                    "roots": "\(machine.activeRoots)",
                                    "contact": machine.lastContact
                                ]
                            )
                        )
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)

                        HStack {
                            Text(
                                InboxFormat.render(
                                    String(localized: "settings.machine.stale_after", table: "Inbox"),
                                    ["interval": machine.staleInterval]
                                )
                            )
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.tertiary)
                            Spacer()
                            if !machine.isCurrent {
                                Button(String(localized: "settings.host.connect", table: "Inbox")) {
                                    Task { await store.connectHost(envId: machine.id) }
                                }
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.accent)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                            }
                            if let pairedHost = store.pairedHosts.first(where: { $0.envId == machine.id }) {
                                Button(String(localized: "settings.host.forget", table: "Inbox")) {
                                    revokeHostTarget = pairedHost
                                }
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.danger)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                            }
                        }
                    }
                    .padding(14)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(machine.isCurrent ? AkortColor.focus : AkortColor.cardEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("settings.machine.\(machine.id)")
                }

                pairedDevicesSection

                RoiUsageSection(store: store)
                DocsMapSection(store: store)
                DaemonUpdateSection(store: store)

                HStack {
                    Text("settings.capability_matrix")
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Spacer()
                    Text(
                        String(
                            localized: "settings.capability.columns.count",
                            defaultValue: "\(HarnessCapabilityRow.allOrderedColumns.count) capabilities"
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                }

                ForEach(store.capabilities) { row in
                    let entries = Self.capabilityEntries(for: row)
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Text(row.name)
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                            Spacer()
                            Text(row.statusLabel)
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.muted)
                            Button {
                                Task { await store.refreshHarnessCapabilities(harnessKey: row.id) }
                            } label: {
                                Image(systemName: "arrow.clockwise")
                                    .foregroundStyle(AkortColor.muted)
                                    .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                            }
                            .accessibilityLabel(String(localized: "settings.capability.refresh", table: "Inbox"))
                            .accessibilityIdentifier("settings.capability.refresh.\(row.id)")
                        }

                        ForEach(entries) { entry in
                            HStack {
                                Text(entry.column)
                                    .font(AkortTypography.metadata)
                                    .foregroundStyle(AkortColor.muted)
                                Spacer()
                                Text("\(entry.support.glyph) \(entry.support.accessibleLabel)")
                                    .font(AkortTypography.metadata)
                                    .foregroundStyle(entry.support == .unknown ? AkortColor.tertiary : AkortColor.body)
                            }
                            .accessibilityIdentifier("settings.capability.\(row.id).\(entry.index)")
                        }

                        if entries.contains(where: { $0.support == .unknown }) {
                            Text("settings.capability.unknown_hint")
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.tertiary)
                        }
                    }
                    .padding(14)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(AkortColor.cardEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("settings.capability.row.\(row.id)")
                }
            }
            .padding(.horizontal, AkortMetrics.sideGutter)
            .padding(.vertical, 12)
        }
        .background(AkortColor.bg)
        .navigationTitle("tab.settings")
        .sheet(isPresented: $isPairingSheetPresented) {
            PairingFlowSheet(store: store) {
                isPairingSheetPresented = false
            }
        }
        .confirmationDialog(
            String(localized: "settings.host.forget_confirm_title", table: "Inbox"),
            isPresented: Binding(
                get: { revokeHostTarget != nil },
                set: { if !$0 { revokeHostTarget = nil } }
            ),
            presenting: revokeHostTarget
        ) { host in
            Button(String(localized: "settings.host.forget_confirm_action", table: "Inbox"), role: .destructive) {
                let envId = host.envId
                Task { await store.forgetHost(envId: envId) }
                revokeHostTarget = nil
            }
            Button("common.cancel", role: .cancel) {
                revokeHostTarget = nil
            }
        } message: { host in
            Text(
                InboxFormat.render(
                    String(localized: "settings.host.forget_confirm_message", table: "Inbox"),
                    ["host": host.envId]
                )
            )
        }
        .confirmationDialog(
            String(localized: "settings.device.revoke_confirm_title"),
            isPresented: Binding(
                get: { revokeDeviceTarget != nil },
                set: { if !$0 { revokeDeviceTarget = nil } }
            ),
            presenting: revokeDeviceTarget
        ) { device in
            Button("settings.device.revoke_confirm_action", role: .destructive) {
                let deviceId = device.id
                revokeDeviceTarget = nil
                Task {
                    revokingDeviceId = deviceId
                    revokeDeviceError = nil
                    let revoked = await store.revokeDevice(deviceId: deviceId)
                    if !revoked {
                        revokeDeviceError = store.lastBridgeError ?? String(localized: "settings.device.revoke_failed")
                    }
                    revokingDeviceId = nil
                }
            }
            .accessibilityIdentifier("settings.device.revoke_confirm")
            Button("common.cancel", role: .cancel) {
                revokeDeviceTarget = nil
            }
        } message: { device in
            Text(
                String.localizedStringWithFormat(
                    String(localized: "settings.device.revoke_confirm_message"),
                    device.label,
                    device.id
                )
            )
        }
    }

    private var pairedDevicesSection: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                VStack(alignment: .leading, spacing: 2) {
                    Text("settings.paired_devices.title")
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                    Text(
                        String(
                            localized: "settings.paired_devices.count",
                            defaultValue: "\(store.pairedDevices.count) paired devices"
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                }
                Spacer()
                Button {
                    Task { await store.refreshPairedDevices() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .foregroundStyle(AkortColor.muted)
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }
                .accessibilityLabel(String(localized: "settings.paired_devices.refresh"))
                .accessibilityIdentifier("settings.paired_devices.refresh")
            }

            if let revokeDeviceError, !revokeDeviceError.isEmpty {
                HStack(spacing: 8) {
                    Image(systemName: "exclamationmark.triangle.fill")
                        .foregroundStyle(AkortColor.stateFailed)
                    Text(revokeDeviceError)
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.ink)
                    Spacer()
                    Button {
                        self.revokeDeviceError = nil
                    } label: {
                        Image(systemName: "xmark")
                            .foregroundStyle(AkortColor.muted)
                            .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                    }
                    .accessibilityLabel(String(localized: "inbox.error.dismiss", table: "Inbox"))
                }
                .padding(10)
                .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                .accessibilityIdentifier("settings.paired_devices.error")
            }

            if store.isEnvironmentDisconnected {
                Text("settings.paired_devices.offline_hint")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.reconnect)
            }

            if store.pairedDevices.isEmpty {
                Text("settings.paired_devices.empty")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .accessibilityIdentifier("settings.paired_devices.empty")
            } else {
                ForEach(store.pairedDevices) { device in
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(device.label)
                                    .font(AkortTypography.sectionTitle)
                                    .foregroundStyle(AkortColor.ink)
                                Text("\(device.platformKey) · \(device.id)")
                                    .font(AkortTypography.mono)
                                    .foregroundStyle(AkortColor.muted)
                            }
                            Spacer()
                            Text(LocalizedStringKey(device.revoked ? "settings.paired_devices.status_revoked" : "settings.paired_devices.status_active"))
                                .font(AkortTypography.badge)
                                .foregroundStyle(device.revoked ? AkortColor.danger : AkortColor.stateRunning)
                        }

                        HStack {
                            VStack(alignment: .leading, spacing: 2) {
                                Text(device.principalId)
                                    .font(AkortTypography.metadata)
                                    .foregroundStyle(AkortColor.tertiary)
                                if let lastSeenMs = device.lastSeenMs {
                                    Text(
                                        String.localizedStringWithFormat(
                                            String(localized: "settings.paired_devices.last_seen"),
                                            InboxFormat.formatTimestampMs(lastSeenMs)
                                        )
                                    )
                                    .font(AkortTypography.metadata)
                                    .foregroundStyle(AkortColor.tertiary)
                                }
                            }
                            Spacer()
                            if !device.revoked {
                                Button("settings.revoke_device") {
                                    revokeDeviceTarget = device
                                }
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.danger)
                                .padding(.horizontal, 12)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                                .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                                .disabled(store.isEnvironmentDisconnected || revokingDeviceId == device.id)
                                .accessibilityIdentifier("settings.device.revoke.\(device.id)")
                            }
                        }
                    }
                    .padding(14)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(AkortColor.cardEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("settings.device.\(device.id)")
                }
            }
        }
        .accessibilityIdentifier("settings.paired_devices.section")
    }
}
