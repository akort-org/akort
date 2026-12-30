import Foundation
import SwiftUI
#if canImport(UIKit)
import UIKit
#endif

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

private func defaultStorageDirectory() -> String? {
    FileManager.default
        .urls(for: .applicationSupportDirectory, in: .userDomainMask)
        .first?
        .appendingPathComponent("Akort", isDirectory: true)
        .path
}

private func resolvedPersistentDeviceId() -> String {
    if let explicit = envString("AKORT_DEVICE_ID") {
        return explicit
    }
    let key = "dev.akort.mobile.device_id"
    if let existing = UserDefaults.standard.string(forKey: key), !existing.isEmpty {
        return existing
    }
    let generated = "ios-\(UUID().uuidString.lowercased())"
    UserDefaults.standard.set(generated, forKey: key)
    return generated
}

#if canImport(UIKit)
@MainActor
public final class AkortAppDelegate: NSObject, UIApplicationDelegate {
    public var onPushToken: (@MainActor (String) -> Void)?
    public var onPushRegistrationError: (@MainActor (String) -> Void)?
    public private(set) var pendingPushToken: String?

    public override init() {
        super.init()
    }

    public func application(
        _ application: UIApplication,
        didFinishLaunchingWithOptions launchOptions: [UIApplication.LaunchOptionsKey: Any]? = nil
    ) -> Bool {
        _ = launchOptions
        application.registerForRemoteNotifications()
        return true
    }

    public func application(
        _ application: UIApplication,
        didRegisterForRemoteNotificationsWithDeviceToken deviceToken: Data
    ) {
        _ = application
        let token = deviceToken.map { String(format: "%02x", $0) }.joined()
        pendingPushToken = token
        onPushToken?(token)
    }

    public func application(
        _ application: UIApplication,
        didFailToRegisterForRemoteNotificationsWithError error: Error
    ) {
        _ = application
        onPushRegistrationError?(error.localizedDescription)
    }
}
#endif

public struct DeepLinkThreadRoute: Identifiable, Equatable {
    public let mission: MissionRow
    public let threadId: String
    public var id: String { "\(mission.id):\(threadId)" }
}

public struct DeepLinkDocRoute: Identifiable, Equatable {
    public let projectId: String
    public let docId: String
    public let section: String?
    public var id: String { "\(projectId):\(docId):\(section ?? "")" }
}

@main
public struct AkortApp: App {
    #if canImport(UIKit)
    @UIApplicationDelegateAdaptor(AkortAppDelegate.self) private var appDelegate
    #endif
    @Environment(\.scenePhase) private var scenePhase
    @State private var store: AkortMobileStore
    @State private var selectedTab: RootDestination = .missions
    @State private var deepLinkedThread: DeepLinkThreadRoute?
    @State private var deepLinkedDoc: DeepLinkDocRoute?
    @State private var activePlanPrRoute: PlanPrRoute?

    @MainActor
    public init() {
        _store = State(initialValue: Self.makeStore())
    }

    private static func isShadowDevModeEnabled() -> Bool {
        #if DEBUG
        if ProcessInfo.processInfo.arguments.contains("--akort-shadow-dev") {
            return true
        }
        if let flag = envString("AKORT_MOBILE_SHADOW_DEV")?.lowercased(),
           flag == "1" || flag == "true" || flag == "yes" {
            return true
        }
        #endif
        return false
    }

    @MainActor
    private static func makeStore() -> AkortMobileStore {
        if isShadowDevModeEnabled() {
            return AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        }

        let rawMode = envString("AKORT_BACKEND_MODE")?.lowercased()
        let environmentId = envString("AKORT_ENVIRONMENT_ID") ?? "env-studio"
        let principalId = envString("AKORT_PRINCIPAL_ID") ?? "principal-ios"
        let deviceId = resolvedPersistentDeviceId()
        let storageDir = envString("AKORT_STORAGE_DIR") ?? defaultStorageDirectory()

        if rawMode == "grpc" {
            guard let grpcEndpoint = envString("AKORT_GRPC_ENDPOINT") else {
                return AkortMobileStore(
                    client: UnavailableAkortMobileClient(
                        mode: .grpc(endpoint: ""),
                        errorMessage: String(localized: "error.grpc_endpoint_missing")
                    )
                )
            }
            return AkortMobileStore.make(
                mode: .grpc(endpoint: grpcEndpoint),
                environmentId: environmentId,
                principalId: principalId,
                deviceId: deviceId,
                storageDir: storageDir
            )
        }

        return AkortMobileStore.makePaired(
            storageDir: storageDir,
            deviceId: deviceId,
            principalId: principalId,
            deviceLabel: envString("AKORT_DEVICE_LABEL") ?? "Akort iOS",
            initialEnvId: envString("AKORT_INITIAL_ENV_ID") ?? envString("AKORT_ENVIRONMENT_ID")
        )
    }

    @MainActor
    private func handleOpenURL(_ url: URL) async {
        do {
            let target = try store.parseDeepLink(url: url.absoluteString)
            store.activeDeepLinkTarget = target
            switch target {
            case .mission(let environmentId, let missionId):
                if let environmentId, !environmentId.isEmpty {
                    await store.selectHost(envId: environmentId)
                }
                await store.selectMission(missionId)
                selectedTab = .tree
            case .thread(let environmentId, let threadId, let missionId):
                if let environmentId, !environmentId.isEmpty {
                    await store.selectHost(envId: environmentId)
                }
                let matchedMission = missionId.flatMap { id in store.missions.first(where: { $0.id == id }) }
                    ?? store.missions.first(where: { $0.rootThreadId == threadId })
                if let matchedMission {
                    await store.selectMission(matchedMission.id)
                } else if let missionId {
                    await store.selectMission(missionId)
                }
                await store.openThread(threadId: threadId)
                let routeMission = matchedMission ?? MissionRow(
                    id: missionId ?? threadId,
                    project: "",
                    title: threadId,
                    hostBadge: environmentId ?? "",
                    state: .running,
                    overlay: nil,
                    activeAgentCount: 0,
                    updatedLabel: "",
                    rootThreadId: threadId,
                    ownerEpoch: 0
                )
                selectedTab = .missions
                deepLinkedThread = DeepLinkThreadRoute(mission: routeMission, threadId: threadId)
            case .needsYou(let environmentId, let requestId):
                if let environmentId, !environmentId.isEmpty {
                    await store.selectHost(envId: environmentId)
                }
                store.focusedNeedsYouRequestId = requestId
                selectedTab = .needsYou
            case .pr(let environmentId, let prId):
                if let environmentId, !environmentId.isEmpty {
                    await store.selectHost(envId: environmentId)
                }
                store.focusedPrId = prId
                selectedTab = .missions
                activePlanPrRoute = PlanPrRoute(initialSection: .planPr, prId: prId)
            case .doc(let environmentId, let projectId, let docId, let section):
                if let environmentId, !environmentId.isEmpty {
                    await store.selectHost(envId: environmentId)
                }
                selectedTab = .settings
                deepLinkedDoc = DeepLinkDocRoute(projectId: projectId, docId: docId, section: section)
            }
        } catch {
            store.lastBridgeError = error.localizedDescription.isEmpty
                ? String(localized: "deep_link.invalid_url")
                : error.localizedDescription
        }
    }

    public var body: some Scene {
        WindowGroup {
            AkortRootShell(
                store: store,
                selectedTab: $selectedTab,
                deepLinkedThread: $deepLinkedThread,
                deepLinkedDoc: $deepLinkedDoc,
                activePlanPrRoute: $activePlanPrRoute
            )
            .preferredColorScheme(.dark)
            .task {
                #if canImport(UIKit)
                let targetStore = store
                appDelegate.onPushToken = { token in
                    Task { @MainActor in
                        await targetStore.registerPushToken(token: token, privacy: .generic)
                    }
                }
                appDelegate.onPushRegistrationError = { message in
                    targetStore.pushRegistrationError = message
                }
                if let pendingToken = appDelegate.pendingPushToken {
                    await targetStore.registerPushToken(token: pendingToken, privacy: .generic)
                }
                #endif
                await bootstrapAndSelectFirstMission(store)
            }
            .onOpenURL { url in
                Task { await handleOpenURL(url) }
            }
            .onChange(of: scenePhase) { _, nextPhase in
                switch nextPhase {
                case .background:
                    Task { await store.suspend() }
                case .active:
                    Task { await store.resume() }
                case .inactive:
                    break
                @unknown default:
                    break
                }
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
    @Binding public var deepLinkedThread: DeepLinkThreadRoute?
    @Binding public var deepLinkedDoc: DeepLinkDocRoute?
    @Binding public var activePlanPrRoute: PlanPrRoute?
    @State private var isPairingSheetPresented: Bool = false
    @State private var isMissionsPlanPrPushed: Bool = false
    @State private var isTreePlanPrPushed: Bool = false

    public init(
        store: AkortMobileStore,
        selectedTab: Binding<RootDestination>,
        deepLinkedThread: Binding<DeepLinkThreadRoute?> = .constant(nil),
        deepLinkedDoc: Binding<DeepLinkDocRoute?> = .constant(nil),
        activePlanPrRoute: Binding<PlanPrRoute?> = .constant(nil)
    ) {
        self.store = store
        self._selectedTab = selectedTab
        self._deepLinkedThread = deepLinkedThread
        self._deepLinkedDoc = deepLinkedDoc
        self._activePlanPrRoute = activePlanPrRoute
    }

    private var needsHostConnectionBanner: Bool {
        !store.isUsingShadowBackend && !store.hasActiveSession
    }

    private var unresolvedNeedsYouCount: Int {
        store.needsYouItems.filter { $0.desktopOutcome == nil }.count
    }

    public var body: some View {
        VStack(spacing: 0) {
            if needsHostConnectionBanner {
                HostConnectionBanner(
                    store: store,
                    onRetry: { Task { await store.retryConnection() } },
                    onPair: { isPairingSheetPresented = true }
                )
            }

            if let prId = store.focusedPrId, !prId.isEmpty {
                HStack(spacing: 8) {
                    Image(systemName: "arrow.triangle.pull")
                        .foregroundStyle(AkortColor.accent)
                    Text(
                        String.localizedStringWithFormat(
                            String(localized: "deep_link.pr_banner"),
                            prId
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.ink)
                    Spacer()
                    Button("plan_pr.open_action") {
                        activePlanPrRoute = PlanPrRoute(initialSection: .planPr, prId: prId)
                    }
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.accent)
                    .accessibilityIdentifier("deeplink.pr.open")
                    Button("deep_link.doc_close") {
                        store.focusedPrId = nil
                    }
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.muted)
                }
                .padding(.horizontal, AkortMetrics.sideGutter)
                .padding(.vertical, 8)
                .background(AkortColor.panel)
                .accessibilityIdentifier("deeplink.pr.banner")
            }

            TabView(selection: $selectedTab) {
                NavigationStack {
                    MissionsView(store: store, onOpenNeedsYou: { selectedTab = .needsYou })
                        .toolbar {
                            ToolbarItem(placement: .primaryAction) {
                                Button {
                                    isMissionsPlanPrPushed = true
                                } label: {
                                    Label("plan_pr.nav_button", systemImage: "arrow.triangle.pull")
                                }
                                .accessibilityIdentifier("nav.plan_pr")
                            }
                        }
                        .navigationDestination(isPresented: $isMissionsPlanPrPushed) {
                            PlanPrView(store: store)
                        }
                }
                .tabItem {
                    Label("tab.missions", systemImage: "square.stack.3d.up")
                }
                .accessibilityIdentifier("nav.missions")
                .tag(RootDestination.missions)

                NavigationStack {
                    TreeOutlineView(store: store)
                        .toolbar {
                            ToolbarItem(placement: .primaryAction) {
                                Button {
                                    isTreePlanPrPushed = true
                                } label: {
                                    Label("plan_pr.nav_button", systemImage: "arrow.triangle.pull")
                                }
                                .accessibilityIdentifier("nav.tree.plan_pr")
                            }
                        }
                        .navigationDestination(isPresented: $isTreePlanPrPushed) {
                            PlanPrView(store: store)
                        }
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
                .badge(unresolvedNeedsYouCount)
                .accessibilityValue(
                    String(
                        localized: "needs_you.pending.count",
                        defaultValue: "\(unresolvedNeedsYouCount) approvals waiting"
                    )
                )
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
        }
        .tint(AkortColor.primary)
        .background(AkortColor.bg)
        .task(id: selectedTab) {
            await ensureTreeLoaded(tab: selectedTab, store: store)
        }
        .sheet(isPresented: $isPairingSheetPresented) {
            PairingFlowSheet(store: store) {
                isPairingSheetPresented = false
            }
        }
        .sheet(item: $deepLinkedThread) { route in
            NavigationStack {
                ThreadView(store: store, mission: route.mission, threadId: route.threadId)
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) {
                            Button("deep_link.doc_close") {
                                deepLinkedThread = nil
                            }
                        }
                    }
            }
        }
        .sheet(item: $deepLinkedDoc) { route in
            DeepLinkDocReaderSheet(store: store, route: route) {
                deepLinkedDoc = nil
            }
        }
        .sheet(item: $activePlanPrRoute) { route in
            NavigationStack {
                PlanPrView(store: store, initialSection: route.initialSection, focusedPrId: route.prId)
                    .toolbar {
                        ToolbarItem(placement: .cancellationAction) {
                            Button("deep_link.doc_close") {
                                activePlanPrRoute = nil
                            }
                        }
                    }
            }
        }
    }
}

private struct HostConnectionBanner: View {
    @Bindable var store: AkortMobileStore
    let onRetry: () -> Void
    let onPair: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Image(systemName: store.lastBridgeError != nil ? "exclamationmark.triangle.fill" : "link.badge.plus")
                    .foregroundStyle(store.lastBridgeError != nil ? AkortColor.danger : AkortColor.reconnect)
                Text(LocalizedStringKey(store.lastBridgeError != nil ? "connection.error_title" : "connection.unpaired_title"))
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
            }

            if let error = store.lastBridgeError, !error.isEmpty {
                Text(error)
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.body)
                    .lineLimit(3)
            } else {
                Text("connection.unpaired_hint")
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
            }

            HStack(spacing: 10) {
                Button(action: onRetry) {
                    Text("connection.retry")
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                }
                .accessibilityIdentifier("connection.retry.button")

                Button(action: onPair) {
                    Text("connection.pair_host")
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.onPrimary)
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                }
                .accessibilityIdentifier("connection.pair.button")

                Spacer()
            }
        }
        .padding(12)
        .background(AkortColor.warn)
        .accessibilityIdentifier("connection.error.banner")
    }
}

private struct DeepLinkDocReaderSheet: View {
    @Bindable var store: AkortMobileStore
    let route: DeepLinkDocRoute
    let onDismiss: () -> Void

    @State private var result: DocReadResultRecord?

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 12) {
                HStack {
                    Text(result?.meta.title ?? route.docId)
                        .font(AkortTypography.navTitle)
                        .foregroundStyle(AkortColor.ink)
                    Spacer()
                    Button("deep_link.doc_close", action: onDismiss)
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                }

                if let result {
                    switch result.content {
                    case .body(let markdown):
                        InertRichContentView(markdown: markdown)
                    case .toc(let entries):
                        ForEach(Array(entries.enumerated()), id: \.offset) { _, entry in
                            Text(entry.heading)
                                .font(AkortTypography.body)
                                .foregroundStyle(AkortColor.ink)
                        }
                    }
                } else {
                    Text("deep_link.doc_loading")
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                }
            }
            .padding(AkortMetrics.sideGutter)
        }
        .background(AkortColor.palette)
        .task(id: route.id) {
            result = await store.readDoc(
                projectId: route.projectId,
                docId: route.docId,
                tocOnly: false,
                section: route.section
            )
        }
    }
}
