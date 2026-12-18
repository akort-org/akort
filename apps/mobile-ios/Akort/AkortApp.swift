import Foundation
import SwiftUI

public enum RootDestination: String, Hashable, CaseIterable, Sendable {
    case missions
    case tree
    case needsYou
    case settings
}

private func envString(_ key: String) -> String? {
    let value = ProcessInfo.processInfo.environment[key]?.trimmingCharacters(in: .whitespacesAndNewlines)
    return value?.isEmpty == false ? value : nil
}

@main
public struct AkortApp: App {
    @State private var store: AkortMobileStore
    @State private var selectedTab: RootDestination = .missions

    @MainActor
    public init() {
        _store = State(initialValue: Self.makeStore())
    }

    @MainActor
    private static func makeStore() -> AkortMobileStore {
        let rawMode = envString("AKORT_BACKEND_MODE")?.lowercased()
        let grpcEndpoint = rawMode == "grpc" ? envString("AKORT_GRPC_ENDPOINT") : nil
        let environmentId = envString("AKORT_ENVIRONMENT_ID") ?? "env-studio"
        let principalId = envString("AKORT_PRINCIPAL_ID") ?? "principal-ios"
        let deviceId = envString("AKORT_DEVICE_ID") ?? "ios-local"
        let storageDir = envString("AKORT_STORAGE_DIR")
        let mode: BackendMode = grpcEndpoint.map { .grpc(endpoint: $0) } ?? .shadow

        if rawMode == "paired" {
            #if canImport(AkortMobileFFI)
            if let client = FfiAkortMobileClient.connectPaired(
                storageDir: storageDir,
                deviceId: deviceId,
                principalId: principalId,
                deviceLabel: envString("AKORT_DEVICE_LABEL") ?? "Akort iOS",
                initialEnvId: envString("AKORT_INITIAL_ENV_ID") ?? envString("AKORT_ENVIRONMENT_ID")
            ) {
                return AkortMobileStore(client: client)
            }
            #endif
            return AkortMobileStore(client: ShadowAkortMobileClient(mode: mode))
        }

        if rawMode == "grpc", grpcEndpoint == nil {
            return AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        }

        #if canImport(AkortMobileFFI)
        if let grpcEndpoint,
           let client = FfiAkortMobileClient.connect(
               mode: .grpc(endpoint: grpcEndpoint),
               environmentId: environmentId,
               principalId: principalId,
               deviceId: deviceId,
               storageDir: storageDir
           ) {
            return AkortMobileStore(client: client)
        }
        #endif
        return AkortMobileStore(client: ShadowAkortMobileClient(mode: mode))
    }

    public var body: some Scene {
        WindowGroup {
            AkortRootShell(store: store, selectedTab: $selectedTab)
                .preferredColorScheme(.dark)
                .task {
                    await bootstrapAndSelectFirstMission(store)
                }
        }
    }
}

@MainActor
private func bootstrapAndSelectFirstMission(_ store: AkortMobileStore) async {
    await store.bootstrap()
    if store.treeNodes.isEmpty, let firstId = store.missions.first?.id {
        await store.selectMission(firstId)
    }
}

@MainActor
private func ensureTreeLoaded(tab: RootDestination, store: AkortMobileStore) async {
    guard tab == .tree, store.treeNodes.isEmpty, let firstId = store.missions.first?.id else { return }
    await store.selectMission(firstId)
}

public struct AkortRootShell: View {
    @Bindable public var store: AkortMobileStore
    @Binding public var selectedTab: RootDestination

    public init(store: AkortMobileStore, selectedTab: Binding<RootDestination>) {
        self.store = store
        self._selectedTab = selectedTab
    }

    public var body: some View {
        TabView(selection: $selectedTab) {
            NavigationStack {
                MissionsView(store: store, onOpenNeedsYou: { selectedTab = .needsYou })
            }
            .tabItem {
                Label("tab.missions", systemImage: "square.stack.3d.up")
            }
            .accessibilityIdentifier("nav.missions")
            .tag(RootDestination.missions)

            NavigationStack {
                TreeOutlineView(store: store)
            }
            .tabItem {
                Label("tab.tree", systemImage: "point.3.connected.trianglepath.dotted")
            }
            .accessibilityIdentifier("nav.tree")
            .tag(RootDestination.tree)

            NavigationStack {
                InboxView(store: store)
            }
            .tabItem {
                Label("tab.needs_you", systemImage: "diamond")
            }
            .badge(store.needsYouItems.filter { $0.desktopOutcome == nil }.count)
            .accessibilityIdentifier("nav.needs_you")
            .tag(RootDestination.needsYou)

            NavigationStack {
                SettingsView(store: store)
            }
            .tabItem {
                Label("tab.settings", systemImage: "slider.horizontal.3")
            }
            .accessibilityIdentifier("nav.settings")
            .tag(RootDestination.settings)
        }
        .tint(AkortColor.primary)
        .background(AkortColor.bg)
        .task(id: selectedTab) {
            await ensureTreeLoaded(tab: selectedTab, store: store)
        }
    }
}
