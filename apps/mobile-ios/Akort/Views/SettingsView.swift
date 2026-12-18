import SwiftUI

public struct SettingsView: View {
    @Bindable public var store: AkortMobileStore

    @State private var isPairingSheetPresented: Bool = false
    @State private var revokeHostTarget: PairedHostRecord?

    public init(store: AkortMobileStore) {
        self.store = store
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
                                Button("settings.revoke_device") {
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

                RoiUsageSection(store: store)
                DocsMapSection(store: store)
                DaemonUpdateSection(store: store)

                Text("settings.capability_matrix")
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)

                ForEach(store.capabilities) { row in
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
                        }

                        ForEach(Array(zip(HarnessCapabilityRow.orderedColumns, row.fields)), id: \.0) { col, support in
                            HStack {
                                Text(col)
                                    .font(AkortTypography.metadata)
                                    .foregroundStyle(AkortColor.muted)
                                Spacer()
                                Text("\(support.glyph) \(support.accessibleLabel)")
                                    .font(AkortTypography.metadata)
                                    .foregroundStyle(AkortColor.body)
                            }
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
    }
}
