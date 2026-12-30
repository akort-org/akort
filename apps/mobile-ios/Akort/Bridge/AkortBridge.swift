import Foundation
import Observation
#if canImport(Security)
import Security
#endif
#if canImport(AkortMobileFFI)
import AkortMobileFFI
#endif

public enum BackendMode: Equatable, Sendable {
    case paired
    case shadow
    case grpc(endpoint: String)
}

public enum EnvironmentTransport: String, CaseIterable, Codable, Sendable {
    case local = "Local"
    case lan = "LAN"
    case tailscale = "Tailscale"
    case ssh = "SSH"
    case selfHostedRelay = "Self-hosted relay"
}

public enum AccountLifecycleStatus: String, CaseIterable, Codable, Sendable {
    case active = "ACCOUNT_STATUS_ACTIVE"
    case cooldown = "ACCOUNT_STATUS_COOLDOWN"
    case draining = "ACCOUNT_STATUS_DRAINING"
    case disabled = "ACCOUNT_STATUS_DISABLED"
    case disconnected = "ACCOUNT_STATUS_DISCONNECTED"

    public var displayName: String {
        switch self {
        case .active: "Active"
        case .cooldown: "Cooldown"
        case .draining: "Draining"
        case .disabled: "Disabled"
        case .disconnected: "Disconnected"
        }
    }
}

public enum AccountDrainPolicy: String, Codable, Sendable {
    case keepPins = "ACCOUNT_DRAIN_KEEP_PINS"
    case forceMigratePins = "ACCOUNT_DRAIN_FORCE_MIGRATE_PINS"
}

public enum FailbackPolicy: String, CaseIterable, Codable, Sendable, Identifiable {
    case newAgentsImmediately
    case nextTurn
    case manual

    public var id: String { rawValue }

    public var title: String {
        switch self {
        case .newAgentsImmediately: "New agents immediately"
        case .nextTurn: "Next turn"
        case .manual: "Manual"
        }
    }

    public var subtitle: String {
        switch self {
        case .newAgentsImmediately: "Return new launches to primary on recovery while preserving active pins."
        case .nextTurn: "Switch eligible work at the next safe turn boundary."
        case .manual: "Require an explicit switch bound to the current pin generation."
        }
    }
}

public enum RecoveryOutcomeStatus: String, Codable, Sendable {
    case resumed = "RESUMED"
    case stillPaused = "STILL_PAUSED"
    case failedRetryable = "FAILED_RETRYABLE"
    case skipped = "SKIPPED"
}

public enum CapabilitySupport: String, Codable, Sendable {
    case supported
    case partial
    case unavailable
    case unknown

    public var glyph: String {
        switch self {
        case .supported: "●"
        case .partial: "◐"
        case .unavailable: "—"
        case .unknown: "?"
        }
    }

    public var accessibleLabel: String {
        switch self {
        case .supported: "Supported"
        case .partial: "Partial"
        case .unavailable: "Unavailable"
        case .unknown: "Unknown"
        }
    }
}

public struct PageInfo: Equatable, Codable, Sendable {
    public let nextPageToken: String?
    public let hasMore: Bool

    public init(nextPageToken: String?, hasMore: Bool) {
        self.nextPageToken = nextPageToken
        self.hasMore = hasMore
    }
}

public struct RecoveryBatch: Equatable, Codable, Sendable, Identifiable {
    public let recoveryId: String
    public let revision: UInt64
    public let createdAtMs: Int64
    public let totalLeads: UInt32
    public let unresolvedCount: UInt32

    public var id: String { recoveryId }

    public init(
        recoveryId: String,
        revision: UInt64,
        createdAtMs: Int64,
        totalLeads: UInt32,
        unresolvedCount: UInt32
    ) {
        self.recoveryId = recoveryId
        self.revision = revision
        self.createdAtMs = createdAtMs
        self.totalLeads = totalLeads
        self.unresolvedCount = unresolvedCount
    }
}

public struct RecoveryLeadOutcome: Equatable, Codable, Sendable, Identifiable {
    public let leadId: String
    public let status: RecoveryOutcomeStatus
    public let errorClass: String?
    public let detail: String

    public var id: String { leadId }

    public init(leadId: String, status: RecoveryOutcomeStatus, errorClass: String? = nil, detail: String) {
        self.leadId = leadId
        self.status = status
        self.errorClass = errorClass
        self.detail = detail
    }
}

public struct RecoveryLeadEntry: Equatable, Codable, Sendable, Identifiable {
    public let leadId: String
    public let title: String
    public let missionName: String
    public let unresolved: Bool
    public let eligible: Bool
    public let lastOutcome: RecoveryLeadOutcome?

    public var id: String { leadId }

    public init(
        leadId: String,
        title: String,
        missionName: String,
        unresolved: Bool,
        eligible: Bool,
        lastOutcome: RecoveryLeadOutcome? = nil
    ) {
        self.leadId = leadId
        self.title = title
        self.missionName = missionName
        self.unresolved = unresolved
        self.eligible = eligible
        self.lastOutcome = lastOutcome
    }
}

public struct RecoveryLeadPage: Equatable, Sendable {
    public let leads: [RecoveryLeadEntry]
    public let pageInfo: PageInfo
}

public struct ResumeAllResponse: Equatable, Sendable {
    public let recoveryId: String
    public let outcomes: [RecoveryLeadOutcome]
    public let pageInfo: PageInfo
    public let remainingUnresolved: UInt32
}

public struct MissionRow: Equatable, Identifiable, Sendable {
    public let id: String
    public let project: String
    public let title: String
    public let hostBadge: String
    public let state: AgentState
    public let overlay: ReconnectingOverlay?
    public let activeAgentCount: Int
    public let updatedLabel: String
    public let rootThreadId: String
    public let pausePhase: String

    public var isPausedOrPausing: Bool {
        pausePhase.lowercased() != "live"
    }

    public init(
        id: String,
        project: String,
        title: String,
        hostBadge: String,
        state: AgentState,
        overlay: ReconnectingOverlay?,
        activeAgentCount: Int,
        updatedLabel: String,
        rootThreadId: String,
        pausePhase: String = "Live"
    ) {
        self.id = id
        self.project = project
        self.title = title
        self.hostBadge = hostBadge
        self.state = state
        self.overlay = overlay
        self.activeAgentCount = activeAgentCount
        self.updatedLabel = updatedLabel
        self.rootThreadId = rootThreadId
        self.pausePhase = pausePhase
    }
}

public struct ThreadMessage: Equatable, Identifiable, Sendable {
    public let id: String
    public let author: String
    public let roleBadge: String
    public let body: String
    public let timestamp: String
    public let isDecision: Bool
    public let isError: Bool
    public let spawnSubtreeNodeId: String?
    public let spawnLabel: String?
    public let ordinal: UInt64
    public let attachments: [AttachmentRecord]
    public let handoff: HandoffNoticeRecord?
    public let turnId: String

    public init(
        id: String,
        author: String,
        roleBadge: String,
        body: String,
        timestamp: String,
        isDecision: Bool,
        isError: Bool,
        spawnSubtreeNodeId: String? = nil,
        spawnLabel: String? = nil,
        ordinal: UInt64 = 0,
        attachments: [AttachmentRecord] = [],
        handoff: HandoffNoticeRecord? = nil,
        turnId: String = ""
    ) {
        self.id = id
        self.author = author
        self.roleBadge = roleBadge
        self.body = body
        self.timestamp = timestamp
        self.isDecision = isDecision
        self.isError = isError
        self.spawnSubtreeNodeId = spawnSubtreeNodeId
        self.spawnLabel = spawnLabel
        self.ordinal = ordinal
        self.attachments = attachments
        self.handoff = handoff
        self.turnId = turnId
    }
}

public struct PendingOutboxItem: Equatable, Identifiable, Sendable {
    public let clientRequestId: String
    public let threadId: String
    public let body: String
    public let createdAtLabel: String
    public let environmentId: String
    public let deviceId: String
    public let refusedCode: String?
    public let sendError: String?

    public var id: String { clientRequestId }

    public init(
        clientRequestId: String,
        threadId: String,
        body: String,
        createdAtLabel: String,
        environmentId: String = "env-studio",
        deviceId: String = "ios-local",
        refusedCode: String? = nil,
        sendError: String? = nil
    ) {
        self.clientRequestId = clientRequestId
        self.refusedCode = refusedCode
        self.sendError = sendError
        self.threadId = threadId
        self.body = body
        self.createdAtLabel = createdAtLabel
        self.environmentId = environmentId
        self.deviceId = deviceId
    }
}

public struct TreeNodeRow: Equatable, Identifiable, Sendable {
    public let id: String
    public let parentId: String?
    public let missionId: String
    public let title: String
    public let roleLabel: String
    public let depth: Int
    public let state: AgentState
    public let overlay: ReconnectingOverlay?
    public let foldedCount: Int
    public let hasBlockingDescendant: Bool
    public let threadId: String
    public let planNodeId: String?

    public init(
        id: String,
        parentId: String?,
        missionId: String,
        title: String,
        roleLabel: String,
        depth: Int,
        state: AgentState,
        overlay: ReconnectingOverlay?,
        foldedCount: Int,
        hasBlockingDescendant: Bool,
        threadId: String,
        planNodeId: String? = nil
    ) {
        self.id = id
        self.parentId = parentId
        self.missionId = missionId
        self.title = title
        self.roleLabel = roleLabel
        self.depth = depth
        self.state = state
        self.overlay = overlay
        self.foldedCount = foldedCount
        self.hasBlockingDescendant = hasBlockingDescendant
        self.threadId = threadId
        self.planNodeId = planNodeId
    }
}

public struct NeedsYouOption: Equatable, Identifiable, Sendable {
    public let id: String
    public let label: String
    public let isRecommended: Bool
}

public struct NeedsYouItem: Equatable, Identifiable, Sendable {
    public let requestId: String
    public let project: String
    public let mission: String
    public let agent: String
    public let machine: String
    public let ageLabel: String
    public let isBlocking: Bool
    public let title: String
    public let evidenceSummary: String
    public let options: [NeedsYouOption]
    public let desktopOutcome: String?
    public let kind: NeedsYouKind
    public let modelApproval: ModelApprovalDetailRecord?
    public let browserOrigin: BrowserOriginDetailRecord?

    public var id: String { requestId }

    public init(
        requestId: String,
        project: String,
        mission: String,
        agent: String,
        machine: String,
        ageLabel: String,
        isBlocking: Bool,
        title: String,
        evidenceSummary: String,
        options: [NeedsYouOption],
        desktopOutcome: String? = nil,
        kind: NeedsYouKind = .decision,
        modelApproval: ModelApprovalDetailRecord? = nil,
        browserOrigin: BrowserOriginDetailRecord? = nil
    ) {
        self.requestId = requestId
        self.project = project
        self.mission = mission
        self.agent = agent
        self.machine = machine
        self.ageLabel = ageLabel
        self.isBlocking = isBlocking
        self.title = title
        self.evidenceSummary = evidenceSummary
        self.options = options
        self.desktopOutcome = desktopOutcome
        self.kind = kind
        self.modelApproval = modelApproval
        self.browserOrigin = browserOrigin
    }
}

public struct SovereignMachine: Equatable, Identifiable, Sendable {
    public let id: String
    public let name: String
    public let transport: EnvironmentTransport
    public let latencyMs: Int
    public let lastContact: String
    public let loadSummary: String
    public let activeRoots: Int
    public let staleInterval: String
    public let isConnected: Bool
    public let isCurrent: Bool
}

public struct HarnessCapabilityRow: Equatable, Identifiable, Sendable {
    public let id: String
    public let name: String
    public let statusLabel: String
    public let fields: [CapabilitySupport]

    public static let orderedColumns = [
        "Tools", "MCP", "Images", "Plan", "Resume", "Subagents", "Effort", "Cost"
    ]

    public static let allOrderedColumns = orderedColumns + ["Low memory"]
}

public struct AccountRecord: Equatable, Identifiable, Sendable {
    public let id: String
    public let harnessId: String
    public let harnessName: String
    public let label: String
    public let status: AccountLifecycleStatus
    public let activePins: Int
    public let pinGeneration: UInt64
    public let headroomSummary: String
    public let resetFiveHour: String
    public let resetWeekly: String
    public let sampleAge: String
    public let rolloverNote: String?
    public let localSlotsSummary: String?
}

public struct SetAccountStatusRequest: Equatable, Sendable {
    public let harnessId: String
    public let accountId: String
    public let status: AccountLifecycleStatus
    public let drainPolicy: AccountDrainPolicy
    public let idempotencyKey: String
}

public struct FallbackEntry: Equatable, Identifiable, Codable, Sendable {
    public let id: String
    public let harnessId: String
    public let harnessDisplay: String
    public let model: String
    public let effort: String
    public let poolLabel: String
    public let eligible: Bool
    public let skippedReason: String?
    public let executionMode: RouteExecutionMode
    public let environmentId: String

    public init(
        id: String,
        harnessId: String,
        harnessDisplay: String,
        model: String,
        effort: String,
        poolLabel: String,
        eligible: Bool = true,
        skippedReason: String? = nil,
        executionMode: RouteExecutionMode = .localExecution,
        environmentId: String = "env-local"
    ) {
        self.id = id
        self.harnessId = harnessId
        self.harnessDisplay = harnessDisplay
        self.model = model
        self.effort = effort
        self.poolLabel = poolLabel
        self.eligible = eligible
        self.skippedReason = skippedReason
        self.executionMode = executionMode
        self.environmentId = environmentId
    }
}

public struct FallbackPolicy: Equatable, Codable, Sendable {
    public let scopeLabel: String
    public let revision: UInt64
    public var entries: [FallbackEntry]
    public var onMacroQuota: Bool
    public var onProviderOutageAfterSecs: UInt32?
    public var onModelError: Bool
    public var onOfflineUseLocal: Bool
    public var failbackPolicy: FailbackPolicy
    public let id: String
    public let scopeKind: String
    public let scopeValue: String
    public let primaryEnvironmentId: String
    public let primaryHarnessKey: String
    public let primaryModelKey: String
    public let primaryPoolKey: String
    public let primaryEffortKey: String?
    public let primaryExecutionMode: RouteExecutionMode

    public init(
        scopeLabel: String,
        revision: UInt64,
        entries: [FallbackEntry],
        onMacroQuota: Bool,
        onProviderOutageAfterSecs: UInt32?,
        onModelError: Bool,
        onOfflineUseLocal: Bool,
        failbackPolicy: FailbackPolicy,
        id: String = "policy-coordinator",
        scopeKind: String = "role",
        scopeValue: String = "coordinator",
        primaryEnvironmentId: String = "env-local",
        primaryHarnessKey: String = "claude",
        primaryModelKey: String = "claude-opus",
        primaryPoolKey: String = "team",
        primaryEffortKey: String? = "high",
        primaryExecutionMode: RouteExecutionMode = .localExecution
    ) {
        self.scopeLabel = scopeLabel
        self.revision = revision
        self.entries = entries
        self.onMacroQuota = onMacroQuota
        self.onProviderOutageAfterSecs = onProviderOutageAfterSecs
        self.onModelError = onModelError
        self.onOfflineUseLocal = onOfflineUseLocal
        self.failbackPolicy = failbackPolicy
        self.id = id
        self.scopeKind = scopeKind
        self.scopeValue = scopeValue
        self.primaryEnvironmentId = primaryEnvironmentId
        self.primaryHarnessKey = primaryHarnessKey
        self.primaryModelKey = primaryModelKey
        self.primaryPoolKey = primaryPoolKey
        self.primaryEffortKey = primaryEffortKey
        self.primaryExecutionMode = primaryExecutionMode
    }

    public func withRevision(_ next: UInt64) -> FallbackPolicy {
        FallbackPolicy(
            scopeLabel: scopeLabel,
            revision: next,
            entries: entries,
            onMacroQuota: onMacroQuota,
            onProviderOutageAfterSecs: onProviderOutageAfterSecs,
            onModelError: onModelError,
            onOfflineUseLocal: onOfflineUseLocal,
            failbackPolicy: failbackPolicy,
            id: id,
            scopeKind: scopeKind,
            scopeValue: scopeValue,
            primaryEnvironmentId: primaryEnvironmentId,
            primaryHarnessKey: primaryHarnessKey,
            primaryModelKey: primaryModelKey,
            primaryPoolKey: primaryPoolKey,
            primaryEffortKey: primaryEffortKey,
            primaryExecutionMode: primaryExecutionMode
        )
    }
}

public enum RouteExecutionMode: String, CaseIterable, Codable, Sendable {
    case localExecution
    case remoteInference
}

public enum ReceiptPhase: String, Codable, Sendable {
    case accepted
    case completed
    case rejected
    case failed
    case pendingOffline

    public var isSuccess: Bool {
        switch self {
        case .accepted, .completed, .pendingOffline: true
        case .rejected, .failed: false
        }
    }
}

public struct ReceiptRecord: Equatable, Codable, Sendable {
    public let clientRequestId: String
    public let phase: ReceiptPhase
    public let revision: UInt64
    public let resultId: String?
    public let issueCode: String?

    public init(clientRequestId: String, phase: ReceiptPhase, revision: UInt64 = 0, resultId: String? = nil, issueCode: String? = nil) {
        self.clientRequestId = clientRequestId
        self.phase = phase
        self.revision = revision
        self.resultId = resultId
        self.issueCode = issueCode
    }

    public var failureMessage: String {
        String(localized: "The host did not accept this action (\(issueCode ?? phase.rawValue)).")
    }
}

public let maxMobileArtifactBytes: UInt64 = 16 * 1024 * 1024
public let MAX_MOBILE_ARTIFACT_BYTES: UInt64 = maxMobileArtifactBytes

public enum AkortBridgeError: Error, LocalizedError, Equatable, Sendable {
    case artifactTooLarge(message: String)
    case invalidArgument(message: String)
    case notFound(message: String)
    case conflict(message: String)
    case bridgeFailure(message: String)
    case rejected(message: String)

    public var errorDescription: String? {
        switch self {
        case .artifactTooLarge(let message),
             .invalidArgument(let message),
             .notFound(let message),
             .conflict(let message),
             .bridgeFailure(let message),
             .rejected(let message):
            message
        }
    }
}

public enum AccountSourceKind: String, Codable, Sendable {
    case local = "LOCAL"
    case cliProxy = "CLI_PROXY"
    case custom = "CUSTOM"
}

public enum AccountRefreshOwner: String, Codable, Sendable {
    case localHarness = "LOCAL_HARNESS"
    case cliProxy = "CLI_PROXY"
    case none = "NONE"
}

public struct QuotaWindowRecord: Equatable, Codable, Sendable, Identifiable {
    public let id: String
    public let accountKey: String
    public let windowKey: String
    public let usedFraction: Double
    public let resetsAtMs: Int64?
    public let measuredAtMs: Int64?

    public init(
        id: String,
        accountKey: String,
        windowKey: String,
        usedFraction: Double,
        resetsAtMs: Int64? = nil,
        measuredAtMs: Int64? = nil
    ) {
        self.id = id
        self.accountKey = accountKey
        self.windowKey = windowKey
        self.usedFraction = usedFraction
        self.resetsAtMs = resetsAtMs
        self.measuredAtMs = measuredAtMs
    }
}

public struct AccountSourceRecord: Equatable, Codable, Sendable, Identifiable {
    public let id: String
    public let revision: UInt64
    public let kind: AccountSourceKind
    public let harnessKey: String
    public let label: String
    public let priority: UInt32
    public let enabled: Bool
    public let baseUrl: String?
    public let secretRef: String?
    public let upstreamIdentity: String
    public let refreshOwner: AccountRefreshOwner
    public let homePath: String?
    public let generation: UInt64
    public let accountId: String?
    public let accountStatus: AccountLifecycleStatus?
    public let inCooldown: Bool?
    public let activePins: UInt64
    public let window5h: QuotaWindowRecord?
    public let window7d: QuotaWindowRecord?
    public let quotas: [QuotaWindowRecord]

    public init(
        id: String,
        revision: UInt64,
        kind: AccountSourceKind,
        harnessKey: String,
        label: String,
        priority: UInt32,
        enabled: Bool,
        baseUrl: String?,
        secretRef: String?,
        upstreamIdentity: String,
        refreshOwner: AccountRefreshOwner,
        homePath: String?,
        generation: UInt64,
        accountId: String?,
        accountStatus: AccountLifecycleStatus?,
        inCooldown: Bool?,
        activePins: UInt64,
        window5h: QuotaWindowRecord?,
        window7d: QuotaWindowRecord?,
        quotas: [QuotaWindowRecord]
    ) {
        self.id = id
        self.revision = revision
        self.kind = kind
        self.harnessKey = harnessKey
        self.label = label
        self.priority = priority
        self.enabled = enabled
        self.baseUrl = baseUrl
        self.secretRef = secretRef
        self.upstreamIdentity = upstreamIdentity
        self.refreshOwner = refreshOwner
        self.homePath = homePath
        self.generation = generation
        self.accountId = accountId
        self.accountStatus = accountStatus
        self.inCooldown = inCooldown
        self.activePins = activePins
        self.window5h = window5h
        self.window7d = window7d
        self.quotas = quotas
    }
}

public struct AccountSourceInput: Equatable, Codable, Sendable {
    public let id: String?
    public let revision: UInt64
    public let kind: AccountSourceKind
    public let harnessKey: String
    public let label: String
    public let priority: UInt32
    public let enabled: Bool
    public let baseUrl: String?
    public let secretRef: String?
    public let upstreamIdentity: String
    public let refreshOwner: AccountRefreshOwner
    public let homePath: String?
    public let generation: UInt64

    public init(
        id: String? = nil,
        revision: UInt64 = 0,
        kind: AccountSourceKind,
        harnessKey: String,
        label: String,
        priority: UInt32 = 0,
        enabled: Bool = true,
        baseUrl: String? = nil,
        secretRef: String? = nil,
        upstreamIdentity: String = "",
        refreshOwner: AccountRefreshOwner,
        homePath: String? = nil,
        generation: UInt64 = 0
    ) {
        self.id = id
        self.revision = revision
        self.kind = kind
        self.harnessKey = harnessKey
        self.label = label
        self.priority = priority
        self.enabled = enabled
        self.baseUrl = baseUrl
        self.secretRef = secretRef
        self.upstreamIdentity = upstreamIdentity
        self.refreshOwner = refreshOwner
        self.homePath = homePath
        self.generation = generation
    }

    public init(record: AccountSourceRecord) {
        self.init(
            id: record.id,
            revision: record.revision,
            kind: record.kind,
            harnessKey: record.harnessKey,
            label: record.label,
            priority: record.priority,
            enabled: record.enabled,
            baseUrl: record.baseUrl,
            secretRef: record.secretRef,
            upstreamIdentity: record.upstreamIdentity,
            refreshOwner: record.refreshOwner,
            homePath: record.homePath,
            generation: record.generation
        )
    }
}

public enum NeedsYouKind: String, Codable, Sendable {
    case modelApproval = "MODEL_APPROVAL"
    case browserOrigin = "BROWSER_ORIGIN"
    case decision = "DECISION"
    case approval = "APPROVAL"
    case escalation = "ESCALATION"
    case grant = "GRANT"
    case failedCi = "FAILED_CI"
    case other = "OTHER"
    case actionPrompt = "ACTION_PROMPT"
}

public enum ApprovalDecision: String, Codable, Sendable {
    case allowOnce = "ALLOW_ONCE"
    case allowScope = "ALLOW_SCOPE"
    case deny = "DENY"
}

public struct ModelApprovalBindingRecord: Equatable, Codable, Sendable {
    public let routeSpec: String
    public let selectedModel: String
    public let reasoningEffort: String
    public let accountId: String
    public let accountGeneration: UInt64
    public let policyRevision: UInt64
    public let roleKey: String

    public init(
        routeSpec: String,
        selectedModel: String,
        reasoningEffort: String,
        accountId: String,
        accountGeneration: UInt64,
        policyRevision: UInt64,
        roleKey: String
    ) {
        self.routeSpec = routeSpec
        self.selectedModel = selectedModel
        self.reasoningEffort = reasoningEffort
        self.accountId = accountId
        self.accountGeneration = accountGeneration
        self.policyRevision = policyRevision
        self.roleKey = roleKey
    }
}

public struct ModelApprovalDetailRecord: Equatable, Codable, Sendable {
    public let roleKey: String
    public let primaryModel: String
    public let binding: ModelApprovalBindingRecord

    public init(roleKey: String, primaryModel: String, binding: ModelApprovalBindingRecord) {
        self.roleKey = roleKey
        self.primaryModel = primaryModel
        self.binding = binding
    }
}

public struct ModelApprovalPolicyRecord: Equatable, Codable, Sendable {
    public let roleKey: String
    public let modelKey: String
    public let requireOwnerApproval: Bool
    public let minRemainingQuotaPct: UInt32?
    public let policyRevision: UInt64

    public init(
        roleKey: String,
        modelKey: String,
        requireOwnerApproval: Bool,
        minRemainingQuotaPct: UInt32? = nil,
        policyRevision: UInt64 = 0
    ) {
        self.roleKey = roleKey
        self.modelKey = modelKey
        self.requireOwnerApproval = requireOwnerApproval
        self.minRemainingQuotaPct = minRemainingQuotaPct
        self.policyRevision = policyRevision
    }
}

public enum BrowserTabAttachment: String, Codable, Sendable {
    case akortTabGroup = "AKORT_TAB_GROUP"
    case userAttached = "USER_ATTACHED"
}

public enum ExternalOriginApproval: String, Codable, Sendable {
    case notRequired = "NOT_REQUIRED"
    case pending = "PENDING"
    case approved = "APPROVED"
    case denied = "DENIED"
}

public struct BrowserTabBindingRecord: Equatable, Codable, Sendable, Identifiable {
    public let id: String
    public let revision: UInt64
    public let actorId: String
    public let missionId: String
    public let profileId: String
    public let tabId: String
    public let frameId: String
    public let documentId: String
    public let origin: String
    public let attachment: BrowserTabAttachment
    public let externalOriginApproval: ExternalOriginApproval

    public init(
        id: String,
        revision: UInt64,
        actorId: String,
        missionId: String,
        profileId: String,
        tabId: String,
        frameId: String,
        documentId: String,
        origin: String,
        attachment: BrowserTabAttachment,
        externalOriginApproval: ExternalOriginApproval
    ) {
        self.id = id
        self.revision = revision
        self.actorId = actorId
        self.missionId = missionId
        self.profileId = profileId
        self.tabId = tabId
        self.frameId = frameId
        self.documentId = documentId
        self.origin = origin
        self.attachment = attachment
        self.externalOriginApproval = externalOriginApproval
    }
}

public struct BrowserOriginDetailRecord: Equatable, Codable, Sendable {
    public let binding: BrowserTabBindingRecord?
    public let tool: String
    public let targetOrigin: String
    public let summary: String

    public init(binding: BrowserTabBindingRecord?, tool: String, targetOrigin: String, summary: String) {
        self.binding = binding
        self.tool = tool
        self.targetOrigin = targetOrigin
        self.summary = summary
    }
}

public struct AttachmentRecord: Equatable, Codable, Sendable, Identifiable {
    public let id: String
    public let mediaType: String
    public let byteSize: UInt64
    public let sha256: String
    public let name: String
    public let width: UInt32?
    public let height: UInt32?
    public let artifactId: String?

    public init(
        id: String,
        mediaType: String,
        byteSize: UInt64,
        sha256: String,
        name: String,
        width: UInt32? = nil,
        height: UInt32? = nil,
        artifactId: String? = nil
    ) {
        self.id = id
        self.mediaType = mediaType
        self.byteSize = byteSize
        self.sha256 = sha256
        self.name = name
        self.width = width
        self.height = height
        self.artifactId = artifactId
    }
}

public struct ArtifactBytesResult: Equatable, Sendable {
    public let artifactId: String
    public let sha256: String
    public let totalBytes: UInt64
    public let bytes: Data

    public init(artifactId: String, sha256: String, totalBytes: UInt64, bytes: Data) {
        self.artifactId = artifactId
        self.sha256 = sha256
        self.totalBytes = totalBytes
        self.bytes = bytes
    }
}

public enum HandoffReason: String, Codable, Sendable {
    case manual = "MANUAL"
    case quota = "QUOTA"
    case outage = "OUTAGE"
    case failback = "FAILBACK"
}

public enum CacheImpact: String, Codable, Sendable {
    case warm = "WARM"
    case partial = "PARTIAL"
    case cold = "COLD"
}

public enum ContextPolicy: String, Codable, Sendable {
    case keep = "KEEP"
    case compact = "COMPACT"
    case fresh = "FRESH"
}

public enum ApplyTiming: String, Codable, Sendable {
    case immediate = "IMMEDIATE"
    case nextTurn = "NEXT_TURN"
}

public struct RouteTargetRecord: Equatable, Codable, Sendable {
    public let environmentId: String
    public let harnessKey: String
    public let modelKey: String
    public let poolKey: String
    public let effortKey: String?
    public let executionMode: RouteExecutionMode

    public init(
        environmentId: String,
        harnessKey: String,
        modelKey: String,
        poolKey: String,
        effortKey: String? = nil,
        executionMode: RouteExecutionMode = .localExecution
    ) {
        self.environmentId = environmentId
        self.harnessKey = harnessKey
        self.modelKey = modelKey
        self.poolKey = poolKey
        self.effortKey = effortKey
        self.executionMode = executionMode
    }
}

public struct HandoffSummaryStatsRecord: Equatable, Codable, Sendable {
    public let turnsCompacted: UInt64
    public let tokensBefore: UInt64
    public let tokensAfter: UInt64
    public let filesTouched: UInt64

    public init(turnsCompacted: UInt64, tokensBefore: UInt64, tokensAfter: UInt64, filesTouched: UInt64) {
        self.turnsCompacted = turnsCompacted
        self.tokensBefore = tokensBefore
        self.tokensAfter = tokensAfter
        self.filesTouched = filesTouched
    }
}

public struct HandoffNoticeRecord: Equatable, Codable, Sendable {
    public let fromRoute: RouteTargetRecord
    public let toRoute: RouteTargetRecord
    public let reason: HandoffReason
    public let summaryStats: HandoffSummaryStatsRecord?
    public let cacheImpact: CacheImpact?
    public let fromAccountKey: String
    public let toAccountKey: String
    public let contextPolicy: ContextPolicy?
    public let pinGeneration: UInt64
    public let artifactId: String?

    public init(
        fromRoute: RouteTargetRecord,
        toRoute: RouteTargetRecord,
        reason: HandoffReason,
        summaryStats: HandoffSummaryStatsRecord? = nil,
        cacheImpact: CacheImpact? = nil,
        fromAccountKey: String,
        toAccountKey: String,
        contextPolicy: ContextPolicy? = nil,
        pinGeneration: UInt64,
        artifactId: String? = nil
    ) {
        self.fromRoute = fromRoute
        self.toRoute = toRoute
        self.reason = reason
        self.summaryStats = summaryStats
        self.cacheImpact = cacheImpact
        self.fromAccountKey = fromAccountKey
        self.toAccountKey = toAccountKey
        self.contextPolicy = contextPolicy
        self.pinGeneration = pinGeneration
        self.artifactId = artifactId
    }
}

public struct EntityRefRecord: Equatable, Codable, Sendable {
    public let kind: String
    public let id: String
    public let revision: UInt64

    public init(kind: String, id: String, revision: UInt64) {
        self.kind = kind
        self.id = id
        self.revision = revision
    }
}

public enum DesignGateState: String, Codable, Sendable {
    case pending = "PENDING"
    case approved = "APPROVED"
    case revise = "REVISE"
    case waived = "WAIVED"
}

public enum DesignArtifactSource: Equatable, Codable, Sendable {
    case path(String)
    case externalRef(String)
    case unknown
}

public struct DesignArtifactRecord: Equatable, Codable, Sendable, Identifiable {
    public let id: String
    public let revision: UInt64
    public let planId: String
    public let nodeId: String
    public let source: DesignArtifactSource
    public let contentDigest: String

    public init(
        id: String,
        revision: UInt64,
        planId: String,
        nodeId: String,
        source: DesignArtifactSource,
        contentDigest: String
    ) {
        self.id = id
        self.revision = revision
        self.planId = planId
        self.nodeId = nodeId
        self.source = source
        self.contentDigest = contentDigest
    }
}

public struct DesignGateRecord: Equatable, Codable, Sendable, Identifiable {
    public let nodeId: String
    public let missionId: String?
    public let state: DesignGateState
    public let artifact: DesignArtifactRecord?
    public let decidedBy: String?
    public let reason: String?
    public let decidedAtMs: Int64?
    public let nodeStructuralRevision: UInt64?

    public var id: String { nodeId }

    public var canDecide: Bool { nodeStructuralRevision != nil }

    public init(
        nodeId: String,
        missionId: String? = nil,
        state: DesignGateState,
        artifact: DesignArtifactRecord? = nil,
        decidedBy: String? = nil,
        reason: String? = nil,
        decidedAtMs: Int64? = nil,
        nodeStructuralRevision: UInt64?
    ) {
        self.nodeId = nodeId
        self.missionId = missionId
        self.state = state
        self.artifact = artifact
        self.decidedBy = decidedBy
        self.reason = reason
        self.decidedAtMs = decidedAtMs
        self.nodeStructuralRevision = nodeStructuralRevision
    }
}

public struct PlanAdoptionRecord: Equatable, Codable, Sendable {
    public let agentId: String
    public let nodeId: String
    public let adoptedAtSha: String
    public let dirtySnapshotId: String?
    public let adoptedAtMs: Int64?

    public init(
        agentId: String,
        nodeId: String,
        adoptedAtSha: String,
        dirtySnapshotId: String? = nil,
        adoptedAtMs: Int64? = nil
    ) {
        self.agentId = agentId
        self.nodeId = nodeId
        self.adoptedAtSha = adoptedAtSha
        self.dirtySnapshotId = dirtySnapshotId
        self.adoptedAtMs = adoptedAtMs
    }
}

public struct LaneInspectionRecord: Equatable, Codable, Sendable {
    public let nodeId: String
    public let missionId: String?
    public let untriagedCount: UInt64
    public let blockingOpenCount: UInt64
    public let reviewRounds: UInt32
    public let verdict: String?
    public let reviewedSha: String?
    public let adoption: PlanAdoptionRecord?
    public let nodeStructuralRevision: UInt64?

    public init(
        nodeId: String,
        missionId: String? = nil,
        untriagedCount: UInt64,
        blockingOpenCount: UInt64,
        reviewRounds: UInt32,
        verdict: String? = nil,
        reviewedSha: String? = nil,
        adoption: PlanAdoptionRecord? = nil,
        nodeStructuralRevision: UInt64?
    ) {
        self.nodeId = nodeId
        self.missionId = missionId
        self.untriagedCount = untriagedCount
        self.blockingOpenCount = blockingOpenCount
        self.reviewRounds = reviewRounds
        self.verdict = verdict
        self.reviewedSha = reviewedSha
        self.adoption = adoption
        self.nodeStructuralRevision = nodeStructuralRevision
    }
}

public enum ThreadReadGranteeKind: String, Codable, Sendable {
    case principal = "PRINCIPAL"
    case agent = "AGENT"
}

public struct ThreadReadGrantRecord: Equatable, Codable, Sendable, Identifiable {
    public let id: String
    public let revision: UInt64
    public let threadId: String
    public let missionId: String
    public let granteeId: String
    public let granteeKind: ThreadReadGranteeKind
    public let grantedBy: String
    public let createdAtMs: Int64?
    public let revokedAtMs: Int64?
    public let revokedBy: String?

    public init(
        id: String,
        revision: UInt64,
        threadId: String,
        missionId: String,
        granteeId: String,
        granteeKind: ThreadReadGranteeKind,
        grantedBy: String,
        createdAtMs: Int64? = nil,
        revokedAtMs: Int64? = nil,
        revokedBy: String? = nil
    ) {
        self.id = id
        self.revision = revision
        self.threadId = threadId
        self.missionId = missionId
        self.granteeId = granteeId
        self.granteeKind = granteeKind
        self.grantedBy = grantedBy
        self.createdAtMs = createdAtMs
        self.revokedAtMs = revokedAtMs
        self.revokedBy = revokedBy
    }
}

public struct DelegationEfficiencyRecord: Equatable, Codable, Sendable {
    public let actualTotalTokens: UInt64
    public let actualInputTokens: UInt64
    public let actualCachedTokens: UInt64
    public let actualCostMicros: UInt64
    public let hasCostData: Bool
    public let pricedSampleCount: UInt64
    public let totalSampleCount: UInt64
    public let allSamplesPriced: Bool
    public let usagePagesComplete: Bool
    public let activeAgentCount: UInt64
    public let estimatedSingleThreadTokens: UInt64
    public let estimatedSingleThreadCostMicros: UInt64
    public let inputTokenSavingsPct: UInt8
    public let plannedLaneCount: UInt64
    public let plannedReviewedCount: UInt64
    public let plannedFirstPassCount: UInt64
    public let plannedFirstPassPct: UInt8
    public let plannedAvgRoundsTenths: UInt16
    public let adhocLaneCount: UInt64
    public let adhocReviewedCount: UInt64
    public let adhocFirstPassCount: UInt64
    public let adhocFirstPassPct: UInt8
    public let adhocAvgRoundsTenths: UInt16
    public let resolvedSpecDecisions: UInt64
    public let openSpecDecisions: UInt64
    public let precodeSpecCatches: UInt64
    public let deltaReviewSaves: UInt64
    public let fileLockCollisions: UInt64

    public init(
        actualTotalTokens: UInt64,
        actualInputTokens: UInt64,
        actualCachedTokens: UInt64,
        actualCostMicros: UInt64,
        hasCostData: Bool,
        pricedSampleCount: UInt64,
        totalSampleCount: UInt64,
        allSamplesPriced: Bool,
        usagePagesComplete: Bool,
        activeAgentCount: UInt64,
        estimatedSingleThreadTokens: UInt64,
        estimatedSingleThreadCostMicros: UInt64,
        inputTokenSavingsPct: UInt8,
        plannedLaneCount: UInt64,
        plannedReviewedCount: UInt64,
        plannedFirstPassCount: UInt64,
        plannedFirstPassPct: UInt8,
        plannedAvgRoundsTenths: UInt16,
        adhocLaneCount: UInt64,
        adhocReviewedCount: UInt64,
        adhocFirstPassCount: UInt64,
        adhocFirstPassPct: UInt8,
        adhocAvgRoundsTenths: UInt16,
        resolvedSpecDecisions: UInt64,
        openSpecDecisions: UInt64,
        precodeSpecCatches: UInt64,
        deltaReviewSaves: UInt64,
        fileLockCollisions: UInt64
    ) {
        self.actualTotalTokens = actualTotalTokens
        self.actualInputTokens = actualInputTokens
        self.actualCachedTokens = actualCachedTokens
        self.actualCostMicros = actualCostMicros
        self.hasCostData = hasCostData
        self.pricedSampleCount = pricedSampleCount
        self.totalSampleCount = totalSampleCount
        self.allSamplesPriced = allSamplesPriced
        self.usagePagesComplete = usagePagesComplete
        self.activeAgentCount = activeAgentCount
        self.estimatedSingleThreadTokens = estimatedSingleThreadTokens
        self.estimatedSingleThreadCostMicros = estimatedSingleThreadCostMicros
        self.inputTokenSavingsPct = inputTokenSavingsPct
        self.plannedLaneCount = plannedLaneCount
        self.plannedReviewedCount = plannedReviewedCount
        self.plannedFirstPassCount = plannedFirstPassCount
        self.plannedFirstPassPct = plannedFirstPassPct
        self.plannedAvgRoundsTenths = plannedAvgRoundsTenths
        self.adhocLaneCount = adhocLaneCount
        self.adhocReviewedCount = adhocReviewedCount
        self.adhocFirstPassCount = adhocFirstPassCount
        self.adhocFirstPassPct = adhocFirstPassPct
        self.adhocAvgRoundsTenths = adhocAvgRoundsTenths
        self.resolvedSpecDecisions = resolvedSpecDecisions
        self.openSpecDecisions = openSpecDecisions
        self.precodeSpecCatches = precodeSpecCatches
        self.deltaReviewSaves = deltaReviewSaves
        self.fileLockCollisions = fileLockCollisions
    }
}

public struct MissionRoiSummaryRecord: Equatable, Codable, Sendable {
    public let missionId: String
    public let observedCostMicros: UInt64
    public let coordinatorCostMicros: UInt64
    public let routingSavingsMicros: Int64
    public let contextCounterfactualLowMicros: Int64
    public let contextCounterfactualMidMicros: Int64
    public let contextCounterfactualHighMicros: Int64
    public let compactionsObserved: UInt64
    public let compactionsAvoided200k: UInt64
    public let specCatches: UInt64
    public let specSpendMicros: UInt64
    public let repoMedianFixRoundMicros: UInt64?
    public let repoFixRoundSampleCount: UInt64
    public let pairedDeltaReviewSavingsPct: Double?
    public let fileLockConflictsPrevented: UInt64
    public let pairedCostMicros: UInt64

    public init(
        missionId: String,
        observedCostMicros: UInt64,
        coordinatorCostMicros: UInt64,
        routingSavingsMicros: Int64,
        contextCounterfactualLowMicros: Int64,
        contextCounterfactualMidMicros: Int64,
        contextCounterfactualHighMicros: Int64,
        compactionsObserved: UInt64,
        compactionsAvoided200k: UInt64,
        specCatches: UInt64,
        specSpendMicros: UInt64,
        repoMedianFixRoundMicros: UInt64? = nil,
        repoFixRoundSampleCount: UInt64,
        pairedDeltaReviewSavingsPct: Double? = nil,
        fileLockConflictsPrevented: UInt64,
        pairedCostMicros: UInt64
    ) {
        self.missionId = missionId
        self.observedCostMicros = observedCostMicros
        self.coordinatorCostMicros = coordinatorCostMicros
        self.routingSavingsMicros = routingSavingsMicros
        self.contextCounterfactualLowMicros = contextCounterfactualLowMicros
        self.contextCounterfactualMidMicros = contextCounterfactualMidMicros
        self.contextCounterfactualHighMicros = contextCounterfactualHighMicros
        self.compactionsObserved = compactionsObserved
        self.compactionsAvoided200k = compactionsAvoided200k
        self.specCatches = specCatches
        self.specSpendMicros = specSpendMicros
        self.repoMedianFixRoundMicros = repoMedianFixRoundMicros
        self.repoFixRoundSampleCount = repoFixRoundSampleCount
        self.pairedDeltaReviewSavingsPct = pairedDeltaReviewSavingsPct
        self.fileLockConflictsPrevented = fileLockConflictsPrevented
        self.pairedCostMicros = pairedCostMicros
    }
}

public enum DocKind: String, Codable, Sendable {
    case overview = "OVERVIEW"
    case domain = "DOMAIN"
    case invariant = "INVARIANT"
    case decision = "DECISION"
    case runbook = "RUNBOOK"
    case external = "EXTERNAL"
}

public struct DocMetaRecord: Equatable, Codable, Sendable, Identifiable {
    public let id: String
    public let kind: DocKind
    public let title: String
    public let summary: String
    public let ownsPaths: [String]
    public let tags: [String]
    public let lastVerifiedCommit: String
    public let stale: Bool
    public let staleFiles: [String]
    public let tokenEstimate: UInt64
    public let revision: UInt64
    public let relPath: String

    public init(
        id: String,
        kind: DocKind,
        title: String,
        summary: String,
        ownsPaths: [String] = [],
        tags: [String] = [],
        lastVerifiedCommit: String = "",
        stale: Bool = false,
        staleFiles: [String] = [],
        tokenEstimate: UInt64 = 0,
        revision: UInt64 = 0,
        relPath: String = ""
    ) {
        self.id = id
        self.kind = kind
        self.title = title
        self.summary = summary
        self.ownsPaths = ownsPaths
        self.tags = tags
        self.lastVerifiedCommit = lastVerifiedCommit
        self.stale = stale
        self.staleFiles = staleFiles
        self.tokenEstimate = tokenEstimate
        self.revision = revision
        self.relPath = relPath
    }
}

public struct DocSectionHitRecord: Equatable, Codable, Sendable {
    public let docId: String
    public let relPath: String
    public let heading: String
    public let snippet: String
    public let score: Double
    public let sectionSlug: String
    public let tokenEstimate: UInt64

    public init(
        docId: String,
        relPath: String,
        heading: String,
        snippet: String,
        score: Double,
        sectionSlug: String,
        tokenEstimate: UInt64
    ) {
        self.docId = docId
        self.relPath = relPath
        self.heading = heading
        self.snippet = snippet
        self.score = score
        self.sectionSlug = sectionSlug
        self.tokenEstimate = tokenEstimate
    }
}

public struct DocTocEntryRecord: Equatable, Codable, Sendable {
    public let heading: String
    public let level: UInt32
    public let tokenEstimate: UInt64

    public init(heading: String, level: UInt32, tokenEstimate: UInt64) {
        self.heading = heading
        self.level = level
        self.tokenEstimate = tokenEstimate
    }
}

public enum DocContent: Equatable, Codable, Sendable {
    case body(String)
    case toc([DocTocEntryRecord])
}

public struct DocReadResultRecord: Equatable, Codable, Sendable {
    public let meta: DocMetaRecord
    public let content: DocContent

    public init(meta: DocMetaRecord, content: DocContent) {
        self.meta = meta
        self.content = content
    }
}

public enum UpdatePhase: String, Codable, Sendable {
    case idle = "IDLE"
    case checking = "CHECKING"
    case available = "AVAILABLE"
    case staging = "STAGING"
    case staged = "STAGED"
    case draining = "DRAINING"
    case applying = "APPLYING"
    case rolledBack = "ROLLED_BACK"
    case failed = "FAILED"
}

public enum UpdateApplyTarget: String, Codable, Sendable {
    case desktopOnly = "DESKTOP_ONLY"
    case daemon = "DAEMON"
}

public enum UpdateDrainMode: String, Codable, Sendable {
    case waitActiveTurns = "WAIT_ACTIVE_TURNS"
    case hibernateNow = "HIBERNATE_NOW"
}

public enum UpdateChannel: String, Codable, Sendable {
    case stable = "STABLE"
    case beta = "BETA"
}

public struct UpdatePolicyRecord: Equatable, Codable, Sendable {
    public let autoCheck: Bool
    public let autoStage: Bool
    public let channel: UpdateChannel
    public let drainGraceSecs: UInt32
    public let manifestUrl: String?

    public init(
        autoCheck: Bool,
        autoStage: Bool,
        channel: UpdateChannel,
        drainGraceSecs: UInt32,
        manifestUrl: String? = nil
    ) {
        self.autoCheck = autoCheck
        self.autoStage = autoStage
        self.channel = channel
        self.drainGraceSecs = drainGraceSecs
        self.manifestUrl = manifestUrl
    }
}

public struct UpdateCandidateRecord: Equatable, Codable, Sendable {
    public let version: String
    public let sourceSha: String
    public let minSchemaVersion: UInt32
    public let target: String
    public let sha256: String
    public let sizeBytes: UInt64
    public let changelog: String
    public let url: String

    public init(
        version: String,
        sourceSha: String,
        minSchemaVersion: UInt32,
        target: String,
        sha256: String,
        sizeBytes: UInt64,
        changelog: String,
        url: String
    ) {
        self.version = version
        self.sourceSha = sourceSha
        self.minSchemaVersion = minSchemaVersion
        self.target = target
        self.sha256 = sha256
        self.sizeBytes = sizeBytes
        self.changelog = changelog
        self.url = url
    }
}

public struct UpdateProgressRecord: Equatable, Codable, Sendable {
    public let downloadedBytes: UInt64
    public let totalBytes: UInt64

    public init(downloadedBytes: UInt64, totalBytes: UInt64) {
        self.downloadedBytes = downloadedBytes
        self.totalBytes = totalBytes
    }
}

public struct UpdateStatusRecord: Equatable, Codable, Sendable {
    public let currentVersion: String
    public let currentSourceSha: String
    public let phase: UpdatePhase
    public let policy: UpdatePolicyRecord?
    public let available: UpdateCandidateRecord?
    public let staged: UpdateCandidateRecord?
    public let progress: UpdateProgressRecord?
    public let lastError: String?
    public let lastCheckedAtMs: Int64?
    public let activeUpdateId: String?
    public let pendingTarget: UpdateApplyTarget?

    public init(
        currentVersion: String,
        currentSourceSha: String,
        phase: UpdatePhase,
        policy: UpdatePolicyRecord? = nil,
        available: UpdateCandidateRecord? = nil,
        staged: UpdateCandidateRecord? = nil,
        progress: UpdateProgressRecord? = nil,
        lastError: String? = nil,
        lastCheckedAtMs: Int64? = nil,
        activeUpdateId: String? = nil,
        pendingTarget: UpdateApplyTarget? = nil
    ) {
        self.currentVersion = currentVersion
        self.currentSourceSha = currentSourceSha
        self.phase = phase
        self.policy = policy
        self.available = available
        self.staged = staged
        self.progress = progress
        self.lastError = lastError
        self.lastCheckedAtMs = lastCheckedAtMs
        self.activeUpdateId = activeUpdateId
        self.pendingTarget = pendingTarget
    }
}

public enum RouteMode: String, Codable, Sendable {
    case direct = "DIRECT"
    case coordination = "COORDINATION"
    case directPublic = "DIRECT_PUBLIC"
}

public enum RouteKind: String, Codable, Sendable {
    case directTls = "DIRECT_TLS"
    case meshNoise = "MESH_NOISE"
    case coord = "COORD"
}

public enum HostStatus: String, Codable, Sendable {
    case ready = "READY"
    case reconfirmRequired = "RECONFIRM_REQUIRED"
}

public struct RouteHopRecord: Equatable, Codable, Sendable {
    public let kind: RouteKind
    public let endpoint: String

    public init(kind: RouteKind, endpoint: String) {
        self.kind = kind
        self.endpoint = endpoint
    }
}

public struct HostModesRecord: Equatable, Codable, Sendable {
    public let directEndpoint: String?
    public let coordinationUrl: String?
    public let publicEndpoint: String?
    public let publicAllowedCidrs: [String]
    public let publicAllowsAnyAddress: Bool
    public let order: [RouteMode]
    public let hops: [RouteHopRecord]

    public init(
        directEndpoint: String? = nil,
        coordinationUrl: String? = nil,
        publicEndpoint: String? = nil,
        publicAllowedCidrs: [String] = [],
        publicAllowsAnyAddress: Bool = false,
        order: [RouteMode] = [.direct],
        hops: [RouteHopRecord] = []
    ) {
        self.directEndpoint = directEndpoint
        self.coordinationUrl = coordinationUrl
        self.publicEndpoint = publicEndpoint
        self.publicAllowedCidrs = publicAllowedCidrs
        self.publicAllowsAnyAddress = publicAllowsAnyAddress
        self.order = order
        self.hops = hops
    }
}

public struct PairedHostRecord: Equatable, Codable, Sendable, Identifiable {
    public let envId: String
    public let address: String?
    public let deviceId: String
    public let deviceFingerprint: String
    public let originFingerprint: String
    public let spkiFingerprint: String?
    public let scopes: [String]
    public let pairedAtMs: Int64
    public let status: HostStatus
    public let modes: HostModesRecord
    public let retiredIntentCount: UInt64
    public let retiredIntentsUnreadable: Bool

    public var id: String { envId }
    public var hasRetiredIntents: Bool { retiredIntentsUnreadable || retiredIntentCount > 0 }

    public init(
        envId: String,
        address: String? = nil,
        deviceId: String,
        deviceFingerprint: String,
        originFingerprint: String,
        spkiFingerprint: String? = nil,
        scopes: [String] = [],
        pairedAtMs: Int64,
        status: HostStatus,
        modes: HostModesRecord,
        retiredIntentCount: UInt64 = 0,
        retiredIntentsUnreadable: Bool = false
    ) {
        self.envId = envId
        self.address = address
        self.deviceId = deviceId
        self.deviceFingerprint = deviceFingerprint
        self.originFingerprint = originFingerprint
        self.spkiFingerprint = spkiFingerprint
        self.scopes = scopes
        self.pairedAtMs = pairedAtMs
        self.status = status
        self.modes = modes
        self.retiredIntentCount = retiredIntentCount
        self.retiredIntentsUnreadable = retiredIntentsUnreadable
    }

    public func withModes(_ modes: HostModesRecord) -> PairedHostRecord {
        PairedHostRecord(
            envId: envId,
            address: address,
            deviceId: deviceId,
            deviceFingerprint: deviceFingerprint,
            originFingerprint: originFingerprint,
            spkiFingerprint: spkiFingerprint,
            scopes: scopes,
            pairedAtMs: pairedAtMs,
            status: status,
            modes: modes,
            retiredIntentCount: retiredIntentCount,
            retiredIntentsUnreadable: retiredIntentsUnreadable
        )
    }
}

public struct PendingPairingRecord: Equatable, Codable, Sendable, Identifiable {
    public let pendingId: String
    public let envId: String
    public let address: String?
    public let deviceId: String
    public let deviceFingerprint: String
    public let originFingerprint: String
    public let spkiFingerprint: String?
    public let grantedScopes: [String]
    public let offerExpiresAtMs: Int64
    public let confirmByMs: Int64
    public let originKeyChanged: Bool
    public let replacesExisting: Bool

    public var id: String { pendingId }

    public init(
        pendingId: String,
        envId: String,
        address: String? = nil,
        deviceId: String,
        deviceFingerprint: String,
        originFingerprint: String,
        spkiFingerprint: String? = nil,
        grantedScopes: [String] = [],
        offerExpiresAtMs: Int64,
        confirmByMs: Int64,
        originKeyChanged: Bool = false,
        replacesExisting: Bool = false
    ) {
        self.pendingId = pendingId
        self.envId = envId
        self.address = address
        self.deviceId = deviceId
        self.deviceFingerprint = deviceFingerprint
        self.originFingerprint = originFingerprint
        self.spkiFingerprint = spkiFingerprint
        self.grantedScopes = grantedScopes
        self.offerExpiresAtMs = offerExpiresAtMs
        self.confirmByMs = confirmByMs
        self.originKeyChanged = originKeyChanged
        self.replacesExisting = replacesExisting
    }
}

public enum SteerMethod: String, CaseIterable, Codable, Sendable {
    case sendNow
    case safeRestart
}

public enum PushPlatform: String, CaseIterable, Codable, Sendable {
    case ios
    case android
}

public enum PushPrivacy: String, CaseIterable, Codable, Sendable {
    case generic
    case typed
}

public enum DeepLinkTarget: Equatable, Hashable, Sendable {
    case mission(environmentId: String?, missionId: String)
    case thread(environmentId: String?, threadId: String, missionId: String?)
    case needsYou(environmentId: String?, requestId: String?)
    case pr(environmentId: String?, prId: String)
    case doc(environmentId: String?, projectId: String, docId: String, section: String?)
}

public struct PairedDeviceRecord: Equatable, Identifiable, Codable, Sendable {
    public let id: String
    public let revision: UInt64
    public let label: String
    public let principalId: String
    public let platformKey: String
    public let pairedAtMs: Int64?
    public let lastSeenMs: Int64?
    public let revoked: Bool

    public init(
        id: String,
        revision: UInt64,
        label: String,
        principalId: String,
        platformKey: String,
        pairedAtMs: Int64? = nil,
        lastSeenMs: Int64? = nil,
        revoked: Bool = false
    ) {
        self.id = id
        self.revision = revision
        self.label = label
        self.principalId = principalId
        self.platformKey = platformKey
        self.pairedAtMs = pairedAtMs
        self.lastSeenMs = lastSeenMs
        self.revoked = revoked
    }
}

public struct DevicesPageRecord: Equatable, Sendable {
    public let rows: [PairedDeviceRecord]
    public let nextPageToken: String
    public let hasMore: Bool

    public init(rows: [PairedDeviceRecord], nextPageToken: String = "", hasMore: Bool = false) {
        self.rows = rows
        self.nextPageToken = nextPageToken
        self.hasMore = hasMore
    }
}

public struct MarkerRecord: Equatable, Identifiable, Codable, Sendable {
    public let id: String
    public let revision: UInt64
    public let threadId: String
    public let turnId: String
    public let ordinal: UInt64
    public let label: String
    public let occurredAtMs: Int64?

    public init(
        id: String,
        revision: UInt64,
        threadId: String,
        turnId: String,
        ordinal: UInt64,
        label: String,
        occurredAtMs: Int64? = nil
    ) {
        self.id = id
        self.revision = revision
        self.threadId = threadId
        self.turnId = turnId
        self.ordinal = ordinal
        self.label = label
        self.occurredAtMs = occurredAtMs
    }
}

public struct MarkersPageRecord: Equatable, Sendable {
    public let rows: [MarkerRecord]
    public let complete: Bool
    public let nextPageToken: String?

    public init(rows: [MarkerRecord], complete: Bool = true, nextPageToken: String? = nil) {
        self.rows = rows
        self.complete = complete
        self.nextPageToken = nextPageToken
    }
}

public struct TranscriptPageRecord: Equatable, Sendable {
    public let items: [ThreadMessage]
    public let nextPageToken: String
    public let hasMore: Bool
    public let truncated: Bool
    public let nextAfterOrdinal: UInt64?

    public init(
        items: [ThreadMessage],
        nextPageToken: String = "",
        hasMore: Bool = false,
        truncated: Bool = false,
        nextAfterOrdinal: UInt64? = nil
    ) {
        self.items = items
        self.nextPageToken = nextPageToken
        self.hasMore = hasMore
        self.truncated = truncated
        self.nextAfterOrdinal = nextAfterOrdinal
    }
}

public struct MissionsPageRecord: Equatable, Sendable {
    public let rows: [MissionRow]
    public let nextPageToken: String
    public let hasMore: Bool

    public init(rows: [MissionRow], nextPageToken: String = "", hasMore: Bool = false) {
        self.rows = rows
        self.nextPageToken = nextPageToken
        self.hasMore = hasMore
    }
}

public struct RequestsPageRecord: Equatable, Sendable {
    public let rows: [NeedsYouItem]
    public let nextPageToken: String
    public let hasMore: Bool

    public init(rows: [NeedsYouItem], nextPageToken: String = "", hasMore: Bool = false) {
        self.rows = rows
        self.nextPageToken = nextPageToken
        self.hasMore = hasMore
    }
}

public struct DocsForFilesResultRecord: Equatable, Sendable {
    public let rows: [DocMetaRecord]
    public let truncated: Bool

    public init(rows: [DocMetaRecord], truncated: Bool = false) {
        self.rows = rows
        self.truncated = truncated
    }
}

public enum AkortDeepLinkParser {
    private static let maxDeepLinkBytes = 2048
    private static let maxSegmentBytes = 128
    private static let maxQueryParams = 8

    public static func parse(url: String) throws -> DeepLinkTarget {
        #if canImport(AkortMobileFFI)
        let target = try AkortMobileFFI.parseDeepLink(url: url)
        switch target {
        case .mission(let environmentId, let missionId):
            return .mission(environmentId: environmentId, missionId: missionId)
        case .thread(let environmentId, let threadId, let missionId):
            return .thread(environmentId: environmentId, threadId: threadId, missionId: missionId)
        case .needsYou(let environmentId, let requestId):
            return .needsYou(environmentId: environmentId, requestId: requestId)
        case .pr(let environmentId, let prId):
            return .pr(environmentId: environmentId, prId: prId)
        case .doc(let environmentId, let projectId, let docId, let section):
            return .doc(environmentId: environmentId, projectId: projectId, docId: docId, section: section)
        }
        #else
        return try parseFailClosedFallback(url: url)
        #endif
    }

    private static func validateSegment(_ segment: String) throws {
        guard !segment.isEmpty, segment.utf8.count <= maxSegmentBytes, segment != ".", segment != ".." else {
            throw AkortBridgeError.invalidArgument(message: "deep link segment is invalid")
        }
        for scalar in segment.unicodeScalars {
            let valid = (scalar.value >= 0x30 && scalar.value <= 0x39)
                || (scalar.value >= 0x41 && scalar.value <= 0x5A)
                || (scalar.value >= 0x61 && scalar.value <= 0x7A)
                || scalar == "-" || scalar == "_" || scalar == "." || scalar == ":"
            if !valid {
                throw AkortBridgeError.invalidArgument(message: "deep link segment contains forbidden character")
            }
        }
    }

    private static func parseFailClosedFallback(url: String) throws -> DeepLinkTarget {
        guard !url.isEmpty, url.utf8.count <= maxDeepLinkBytes else {
            throw AkortBridgeError.invalidArgument(message: "deep link is empty or exceeds maximum length")
        }
        for scalar in url.unicodeScalars {
            if CharacterSet.controlCharacters.contains(scalar)
                || CharacterSet.whitespacesAndNewlines.contains(scalar)
                || scalar == "\\" || scalar == "#" || scalar == "@" || scalar == "%" {
                throw AkortBridgeError.invalidArgument(message: "deep link contains forbidden characters")
            }
        }
        guard url.hasPrefix("akort://") else {
            throw AkortBridgeError.invalidArgument(message: "deep link must use the akort:// scheme")
        }
        let rest = String(url.dropFirst("akort://".count))
        guard !rest.isEmpty, !rest.hasPrefix("/") else {
            throw AkortBridgeError.invalidArgument(message: "deep link target must not be empty")
        }
        let pathPart: String
        let queryPart: String?
        if let qIdx = rest.firstIndex(of: "?") {
            pathPart = String(rest[..<qIdx])
            let rawQuery = String(rest[rest.index(after: qIdx)...])
            guard !rawQuery.isEmpty, !rawQuery.contains("?") else {
                throw AkortBridgeError.invalidArgument(message: "deep link query string is malformed")
            }
            queryPart = rawQuery
        } else {
            pathPart = rest
            queryPart = nil
        }
        guard !pathPart.hasSuffix("/"), !pathPart.contains("//") else {
            throw AkortBridgeError.invalidArgument(message: "deep link path contains empty segments")
        }
        let segments = pathPart.split(separator: "/", omittingEmptySubsequences: false).map(String.init)
        for seg in segments {
            try validateSegment(seg)
        }
        var params: [String: String] = [:]
        if let queryPart {
            let pairs = queryPart.split(separator: "&", omittingEmptySubsequences: false)
            guard pairs.count <= maxQueryParams else {
                throw AkortBridgeError.invalidArgument(message: "deep link has too many query parameters")
            }
            for pair in pairs {
                let parts = pair.split(separator: "=", maxSplits: 1, omittingEmptySubsequences: false)
                guard parts.count == 2 else {
                    throw AkortBridgeError.invalidArgument(message: "deep link query parameter must be key=value")
                }
                let k = String(parts[0])
                let v = String(parts[1])
                try validateSegment(k)
                try validateSegment(v)
                guard params[k] == nil else {
                    throw AkortBridgeError.invalidArgument(message: "deep link contains duplicate query parameter")
                }
                params[k] = v
            }
        }
        let pathEnv: String?
        let route: [String]
        if segments.count >= 2, segments[0] == "env" {
            let tail = Array(segments.dropFirst(2))
            guard !tail.isEmpty else {
                throw AkortBridgeError.invalidArgument(message: "deep link env prefix requires a target route")
            }
            pathEnv = segments[1]
            route = tail
        } else {
            pathEnv = nil
            route = segments
        }
        let queryEnv = params.removeValue(forKey: "env")
        if pathEnv != nil && queryEnv != nil {
            throw AkortBridgeError.invalidArgument(message: "deep link must not specify environment in both path and query")
        }
        let envId = pathEnv ?? queryEnv
        let target: DeepLinkTarget
        if route.count == 2, route[0] == "mission" {
            target = .mission(environmentId: envId, missionId: route[1])
        } else if route.count == 2, route[0] == "thread" {
            let missionId = params.removeValue(forKey: "mission")
            target = .thread(environmentId: envId, threadId: route[1], missionId: missionId)
        } else if route.count == 1, route[0] == "needs-you" {
            target = .needsYou(environmentId: envId, requestId: nil)
        } else if route.count == 2, route[0] == "needs-you" {
            target = .needsYou(environmentId: envId, requestId: route[1])
        } else if route.count == 2, route[0] == "pr" {
            target = .pr(environmentId: envId, prId: route[1])
        } else if route.count == 3, route[0] == "doc" {
            let section = params.removeValue(forKey: "section")
            target = .doc(environmentId: envId, projectId: route[1], docId: route[2], section: section)
        } else {
            throw AkortBridgeError.invalidArgument(message: "unsupported deep link target")
        }
        guard params.isEmpty else {
            throw AkortBridgeError.invalidArgument(message: "deep link contains unknown query parameters")
        }
        return target
    }
}

public protocol AkortMobileClient: Sendable {
    var mode: BackendMode { get }
    var lastError: String? { get }
    var staleCollections: Set<String> { get }
    var hasActiveSession: Bool { get }
    var isOfflineSession: Bool { get }
    func setChangeHandler(_ handler: (@Sendable () -> Void)?)
    func refreshSnapshot() async
    func connectHost(envId: String) async -> Bool
    func selectHost(envId: String) async -> Bool
    func openMissionTree(missionId: String) async
    func closeMissionTree(missionId: String) async
    func openThread(threadId: String) async
    func closeThread(threadId: String) async
    /// The host of the current session; empty when there is none.
    var sessionEnvironmentId: String { get }
    func newRequestId() -> String
    func sendMessage(environmentId: String, threadId: String, text: String) async throws -> ReceiptRecord
    /// Stores a message in the outbox without waiting for the network; an error means that it is not stored.
    func queueDraft(environmentId: String, threadId: String, text: String, clientRequestId: String) async throws
    /// Sends a stored message; whatever happens here, the outbox or the host has it.
    func deliverDraft(environmentId: String, clientRequestId: String) async throws -> ReceiptRecord
    func steerAgent(agentId: String, turnId: String, method: SteerMethod, text: String?, promoteItemId: String?) async throws -> ReceiptRecord
    func stopAgent(agentId: String, turnId: String) async throws -> ReceiptRecord
    func pauseMission(missionId: String) async throws -> ReceiptRecord
    func resumeMission(missionId: String) async throws -> ReceiptRecord
    func answerRequest(requestId: String, answer: String, optionKey: String?) async throws -> ReceiptRecord
    func revokeDevice(deviceId: String) async throws -> ReceiptRecord
    func suspend() async throws
    func resume() async throws
    func isSuspended() async -> Bool
    func registerPushToken(platform: PushPlatform, token: String, privacy: PushPrivacy) async throws -> ReceiptRecord
    func unregisterPushToken(platform: PushPlatform?) async throws -> ReceiptRecord
    func parseDeepLink(url: String) throws -> DeepLinkTarget
    func fetchOutbox() async -> [PendingOutboxItem]
    func refreshHarnessCapabilities(harnessKey: String) async -> HarnessCapabilityRow?
    func fetchMissions() async -> [MissionRow]
    func fetchThreadMessages(threadId: String) async -> [ThreadMessage]
    func fetchTreeNodes(missionId: String) async -> [TreeNodeRow]
    func fetchNeedsYou() async -> [NeedsYouItem]
    func fetchMachines() async -> [SovereignMachine]
    func fetchCapabilities() async -> [HarnessCapabilityRow]
    func fetchAccounts() async -> [AccountRecord]
    func fetchFallbackPolicy() async -> FallbackPolicy
    func fetchRecoveryBatch() async -> RecoveryBatch?
    func listRecoveryLeads(recoveryId: String, pageToken: String?) async -> RecoveryLeadPage
    func resumeAll(recoveryId: String, leadIds: [String], idempotencyKey: String) async -> ResumeAllResponse
    func listRecoveryOutcomes(recoveryId: String, idempotencyKey: String, pageToken: String?) async -> ResumeAllResponse
    func listTranscriptPage(threadId: String, pageSize: UInt32, pageToken: String, afterOrdinal: UInt64?, tail: UInt32?, maxTokens: UInt32?, maxItems: UInt32?) async -> TranscriptPageRecord
    func listMissionsPage(projectId: String?, pageSize: UInt32, pageToken: String) async -> MissionsPageRecord
    func listRequestsPage(missionId: String?, pageSize: UInt32, pageToken: String) async -> RequestsPageRecord
    func listDevicesPage(pageSize: UInt32, pageToken: String) async -> DevicesPageRecord
    func listMarkersPage(threadId: String, pageToken: String?) async -> MarkersPageRecord
    func setAccountStatus(_ request: SetAccountStatusRequest) async -> AccountRecord?
    func setFallbackPolicy(_ policy: FallbackPolicy) async throws -> FallbackPolicy

    func refreshAccountSources() async -> [AccountSourceRecord]
    func addAccountSource(_ input: AccountSourceInput) async -> AccountSourceRecord?
    func updateAccountSource(_ input: AccountSourceInput) async -> AccountSourceRecord?
    func setAccountSourceEnabled(sourceId: String, enabled: Bool) async -> AccountSourceRecord?
    func removeAccountSource(sourceId: String) async -> Bool
    func reorderAccountSources(harnessKey: String, sourceIds: [String]) async -> [AccountSourceRecord]

    func fetchModelApprovalPolicies() async -> [ModelApprovalPolicyRecord]
    func approveModel(requestId: String, binding: ModelApprovalBindingRecord) async -> Bool
    func denyModel(requestId: String) async -> Bool
    func fetchModelApprovalPolicy(roleKey: String, modelKey: String) async -> ModelApprovalPolicyRecord?
    func saveModelApprovalPolicy(_ policy: ModelApprovalPolicyRecord) async -> ModelApprovalPolicyRecord?
    func answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision) async -> Bool
    func refreshTabBindings() async -> [BrowserTabBindingRecord]

    func fetchArtifact(artifactId: String, expectedSha256: String, maxBytes: UInt64) async throws -> ArtifactBytesResult
    func latestHandoff(threadId: String) -> HandoffNoticeRecord?
    func switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy) async -> Bool
    func restartAgent(agentId: String, contextPolicy: ContextPolicy) async -> Bool
    func failbackAgent(agentId: String, pinGeneration: UInt64) async -> Bool
    func handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: UInt64) async -> Bool

    func fetchDesignGates() async -> [DesignGateRecord]
    func fetchDesignArtifacts() async -> [DesignArtifactRecord]
    func refreshDesignGate(nodeId: String) async -> DesignGateRecord?
    func approveDesign(nodeId: String, reviewedStructuralRevision: UInt64, artifactRevision: UInt64, contentDigest: String) async -> Bool
    func reviseDesign(nodeId: String, reviewedStructuralRevision: UInt64, artifactRevision: UInt64, feedback: String) async -> Bool
    func waiveDesignGate(nodeId: String, reviewedStructuralRevision: UInt64, reason: String) async -> Bool

    func fetchPlanAdoptions() async -> [PlanAdoptionRecord]
    func adoptAgent(nodeId: String, agentId: String) async -> Bool
    func inspectLane(nodeId: String) async -> LaneInspectionRecord?
    func refreshThreadReadGrants() async -> [ThreadReadGrantRecord]
    func createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind) async -> Bool
    func revokeThreadReadGrant(grantId: String) async -> Bool

    func fetchDelegationEfficiency() async -> DelegationEfficiencyRecord?
    func fetchMissionRoiSummaries() async -> [MissionRoiSummaryRecord]
    func refreshMissionRoi(missionId: String) async -> MissionRoiSummaryRecord?

    func refreshDocs(projectId: String, kind: DocKind?) async -> [DocMetaRecord]
    func searchDocs(projectId: String, query: String, kind: DocKind?) async -> [DocSectionHitRecord]
    func readDoc(projectId: String, docId: String, tocOnly: Bool, section: String?) async -> DocReadResultRecord?
    func refreshStaleDocs(projectId: String) async -> [DocMetaRecord]
    func docsForFiles(projectId: String, paths: [String]) async -> DocsForFilesResultRecord
    func markDocVerified(projectId: String, docId: String, commit: String) async -> Bool
    func upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: UInt64) async -> Bool
    func rebuildDocsIndex(projectId: String) async -> Bool

    func refreshUpdateStatus() async -> UpdateStatusRecord?
    func checkForUpdate(manifestUrl: String?) async -> Bool
    func stageUpdate(version: String) async -> Bool
    func applyUpdate(version: String, target: UpdateApplyTarget?, drainMode: UpdateDrainMode?, graceSecs: UInt32?) async -> Bool
    func cancelUpdate(version: String?) async -> Bool
    func saveUpdatePolicy(_ policy: UpdatePolicyRecord) async -> Bool

    func cancelOutboxEntry(clientRequestId: String) async -> Bool
    func editOutboxEntry(clientRequestId: String, newBody: String) async -> PendingOutboxItem?
    func flushOutbox() async -> [PendingOutboxItem]

    func listPairedHosts() async -> [PairedHostRecord]
    func beginPairingQr(qrText: String, address: String) async -> PendingPairingRecord?
    func beginPairingTyped(address: String, code: String) async -> PendingPairingRecord?
    func confirmPairing(pendingId: String) async -> PairedHostRecord?
    func rejectPairing(pendingId: String) async -> Bool
    func forgetHost(envId: String) async -> Bool
    func enableCoordination(envId: String, coordinationUrl: String) async -> HostModesRecord?
    func disableCoordination(envId: String) async -> HostModesRecord?
    func enableDirectPublic(envId: String, endpoint: String, allowedCidrs: [String], riskAcknowledged: Bool) async -> HostModesRecord?
    func disableDirectPublic(envId: String) async -> HostModesRecord?
    func setRouteOrder(envId: String, order: [RouteMode]) async -> HostModesRecord?
    func fetchRetiredIntents(envId: String) async throws -> [PendingOutboxItem]
    func discardRetiredIntents(envId: String, clientRequestIds: [String]) async -> UInt64
}

public actor ShadowAkortMobileClient: AkortMobileClient {
    public let mode: BackendMode

    private var batch: RecoveryBatch
    private var leads: [RecoveryLeadEntry]
    private var outcomesByKey: [String: [RecoveryLeadOutcome]] = [:]
    private var accounts: [AccountRecord]
    private var fallbackPolicy: FallbackPolicy
    private var accountSources: [AccountSourceRecord] = []
    private var modelApprovalPolicies: [ModelApprovalPolicyRecord] = []
    private var tabBindings: [BrowserTabBindingRecord] = []
    private var designGates: [DesignGateRecord] = []
    private var designArtifacts: [DesignArtifactRecord] = []
    private var planAdoptions: [PlanAdoptionRecord] = []
    private var threadReadGrants: [ThreadReadGrantRecord] = []
    private var updateStatus: UpdateStatusRecord? = UpdateStatusRecord(
        currentVersion: "0.9.0",
        currentSourceSha: "4f1c9a2e",
        phase: .idle,
        policy: UpdatePolicyRecord(autoCheck: true, autoStage: false, channel: .stable, drainGraceSecs: 60, manifestUrl: nil)
    )
    private var docsCatalog: [DocMetaRecord] = [
        DocMetaRecord(
            id: "atlas-overview",
            kind: .overview,
            title: "Atlas overview",
            summary: "What the Atlas courier app does and how its crates fit together.",
            ownsPaths: ["README.md"],
            tags: ["overview"],
            lastVerifiedCommit: "4f1c9a2e",
            staleFiles: [],
            tokenEstimate: 420,
            revision: 1,
            relPath: "docs/atlas-overview.md"
        ),
        DocMetaRecord(
            id: "atlas-refresh-invariant",
            kind: .invariant,
            title: "Map refresh cadence invariant",
            summary: "Pins stay sticky to the owning account across provider probes.",
            ownsPaths: ["apps/atlas/map"],
            tags: ["invariant", "routing"],
            lastVerifiedCommit: "3ab82c11",
            stale: true,
            staleFiles: ["apps/atlas/map/TileCache.swift"],
            tokenEstimate: 610,
            revision: 2,
            relPath: "docs/invariants/refresh.md"
        )
    ]
    private var retiredIntentsByEnv: [String: [PendingOutboxItem]] = [
        "env-north": [
            PendingOutboxItem(
                clientRequestId: "retired-north-01",
                threadId: "thread-north-root",
                body: "Retry the release pipeline check after re-pairing",
                createdAtLabel: "Queued 09:14",
                environmentId: "env-north",
                deviceId: "ios-prev"
            ),
            PendingOutboxItem(
                clientRequestId: "retired-north-02",
                threadId: "thread-north-ci",
                body: "Re-run integration smoke on the previous pairing",
                createdAtLabel: "Queued 09:22",
                environmentId: "env-north",
                deviceId: "ios-prev"
            )
        ]
    ]
    private var pairedHosts: [PairedHostRecord] = [
        PairedHostRecord(
            envId: "env-studio",
            address: "studio-mbp.local:7443",
            deviceId: "ios-local",
            deviceFingerprint: "devfp-ios-local",
            originFingerprint: "origfp-studio",
            spkiFingerprint: "spki-studio",
            scopes: ["read", "act"],
            pairedAtMs: 1_734_050_000_000,
            status: .ready,
            modes: HostModesRecord(directEndpoint: "studio-mbp.local:7443", order: [.direct], hops: [RouteHopRecord(kind: .directTls, endpoint: "studio-mbp.local:7443")]),
            retiredIntentCount: 0
        ),
        PairedHostRecord(
            envId: "env-north",
            address: nil,
            deviceId: "ios-local",
            deviceFingerprint: "devfp-ios-local",
            originFingerprint: "origfp-north",
            spkiFingerprint: nil,
            scopes: ["read", "act"],
            pairedAtMs: 1_733_900_000_000,
            status: .ready,
            modes: HostModesRecord(
                coordinationUrl: "https://coord.akort.example",
                order: [.coordination],
                hops: [RouteHopRecord(kind: .coord, endpoint: "https://coord.akort.example")]
            ),
            retiredIntentCount: 2
        )
    ]
    private var pendingPairings: [String: PendingPairingRecord] = [:]
    private var outbox: [PendingOutboxItem] = []
    private var queuedMessagesByThread: [String: [ThreadMessage]] = [:]
    private var answeredRequestIds: Set<String> = []
    private var isOffline = false
    private var currentEnvironmentId = "env-studio"
    private var artifactFixtures: [String: ArtifactBytesResult] = [
        "art-atlas-log-92": ArtifactBytesResult(
            artifactId: "art-atlas-log-92",
            sha256: "bc0df7a45b2da0e074e0597cafeebfbfa5bd32feeef3e80da256de7b67f3cd32",
            totalBytes: 32,
            bytes: Data("AKORT-ATLAS-LOG-92-TILE-DIFF-503".utf8)
        )
    ]
    private var lastErrorValue: String? = nil
    private var staleCollectionsValue: Set<String> = []
    private var pausedMissionIds: Set<String> = []
    private var stoppedAgentIds: Set<String> = []
    private var suspended: Bool = false
    private var registeredPushTokens: [PushPlatform: (token: String, privacy: PushPrivacy)] = [:]
    private var pairedDevices: [PairedDeviceRecord] = [
        PairedDeviceRecord(
            id: "ios-local",
            revision: 1,
            label: "Akort iOS",
            principalId: "principal-ios",
            platformKey: "ios",
            pairedAtMs: 1_734_000_000_000,
            lastSeenMs: 1_734_104_000_000,
            revoked: false
        )
    ]

    nonisolated public var lastError: String? {
        nil
    }

    nonisolated public var staleCollections: Set<String> {
        []
    }

    nonisolated public var hasActiveSession: Bool {
        true
    }

    nonisolated public var isOfflineSession: Bool {
        false
    }

    private static let sampleHandoffNotice = HandoffNoticeRecord(
        fromRoute: RouteTargetRecord(environmentId: "env-studio", harnessKey: "codex", modelKey: "Codex GPT-5", poolKey: "North", effortKey: "high"),
        toRoute: RouteTargetRecord(environmentId: "env-studio", harnessKey: "claude", modelKey: "Claude Opus", poolKey: "Team", effortKey: "high"),
        reason: .quota,
        summaryStats: HandoffSummaryStatsRecord(turnsCompacted: 2, tokensBefore: 18400, tokensAfter: 6100, filesTouched: 3),
        cacheImpact: .cold,
        fromAccountKey: "acct-codex-north",
        toAccountKey: "acct-claude-team",
        contextPolicy: .compact,
        pinGeneration: 12,
        artifactId: "art-handoff-summary"
    )

    public init(mode: BackendMode = .shadow) {
        self.mode = mode
        self.batch = RecoveryBatch(
            recoveryId: "rec-atlas-01",
            revision: 4,
            createdAtMs: 1_734_100_000_000,
            totalLeads: 3,
            unresolvedCount: 3
        )
        self.leads = [
            RecoveryLeadEntry(leadId: "lead-01", title: "Location stream", missionName: "Atlas", unresolved: true, eligible: true),
            RecoveryLeadEntry(leadId: "lead-02", title: "Map view", missionName: "Atlas", unresolved: true, eligible: true),
            RecoveryLeadEntry(leadId: "lead-03", title: "CI triage #92", missionName: "Beacon", unresolved: true, eligible: true)
        ]
        self.accounts = [
            AccountRecord(
                id: "acct-claude-team",
                harnessId: "claude",
                harnessName: "Claude",
                label: "Team",
                status: .active,
                activePins: 4,
                pinGeneration: 12,
                headroomSummary: "78% headroom",
                resetFiveHour: "5h reset 2h 14m",
                resetWeekly: "Weekly reset Thu 09:00",
                sampleAge: "14s ago",
                rolloverNote: nil,
                localSlotsSummary: nil
            ),
            AccountRecord(
                id: "acct-codex-north",
                harnessId: "codex",
                harnessName: "Codex",
                label: "North",
                status: .active,
                activePins: 2,
                pinGeneration: 8,
                headroomSummary: "64% headroom",
                resetFiveHour: "5h reset 48m",
                resetWeekly: "Weekly reset Sun 00:00",
                sampleAge: "9s ago",
                rolloverNote: "10:42 Codex Studio → North · macro quota",
                localSlotsSummary: nil
            ),
            AccountRecord(
                id: "acct-ag-main",
                harnessId: "antigravity",
                harnessName: "Antigravity",
                label: "Main",
                status: .active,
                activePins: 1,
                pinGeneration: 5,
                headroomSummary: "91% headroom",
                resetFiveHour: "5h reset 4h 05m",
                resetWeekly: "Weekly reset Mon 00:00",
                sampleAge: "22s ago",
                rolloverNote: nil,
                localSlotsSummary: nil
            ),
            AccountRecord(
                id: "acct-opencode-studio",
                harnessId: "opencode",
                harnessName: "OpenCode",
                label: "Studio",
                status: .cooldown,
                activePins: 1,
                pinGeneration: 3,
                headroomSummary: "Burst 429 · retry 38s",
                resetFiveHour: "5h reset 1h 12m",
                resetWeekly: "Weekly reset Fri 18:00",
                sampleAge: "5s ago",
                rolloverNote: nil,
                localSlotsSummary: nil
            ),
            AccountRecord(
                id: "acct-custom-acp",
                harnessId: "custom-acp",
                harnessName: "Custom ACP",
                label: "Internal Runner",
                status: .disabled,
                activePins: 0,
                pinGeneration: 1,
                headroomSummary: "Permission review required",
                resetFiveHour: "Telemetry unknown",
                resetWeekly: "Telemetry unknown",
                sampleAge: "4m ago",
                rolloverNote: nil,
                localSlotsSummary: nil
            ),
            AccountRecord(
                id: "acct-local-vllm",
                harnessId: "local-v1",
                harnessName: "Local /v1 (vLLM · Studio)",
                label: "Studio GPU",
                status: .active,
                activePins: 1,
                pinGeneration: 4,
                headroomSummary: "Qwen4-35B-A3B",
                resetFiveHour: "Prefix cache 3m",
                resetWeekly: "Local endpoint reachable",
                sampleAge: "3s ago",
                rolloverNote: nil,
                localSlotsSummary: "Slots 2/4 · prefix cache 3m"
            )
        ]
        self.fallbackPolicy = FallbackPolicy(
            scopeLabel: "Role · Coordinator",
            revision: 7,
            entries: [
                FallbackEntry(id: "fb-1", harnessId: "claude", harnessDisplay: "Claude", model: "Claude Opus", effort: "high", poolLabel: "Team"),
                FallbackEntry(id: "fb-2", harnessId: "codex", harnessDisplay: "Codex", model: "Codex GPT-5", effort: "high", poolLabel: "North"),
                FallbackEntry(id: "fb-3", harnessId: "antigravity", harnessDisplay: "Antigravity", model: "Antigravity Neon", effort: "medium", poolLabel: "Main"),
                FallbackEntry(id: "fb-4", harnessId: "local-v1", harnessDisplay: "Local /v1 (vLLM · Studio)", model: "Qwen4-35B-A3B", effort: "default", poolLabel: "Studio GPU")
            ],
            onMacroQuota: true,
            onProviderOutageAfterSecs: 90,
            onModelError: true,
            onOfflineUseLocal: true,
            failbackPolicy: .newAgentsImmediately
        )
        self.accountSources = [
            AccountSourceRecord(
                id: "src-claude-team",
                revision: 4,
                kind: .cliProxy,
                harnessKey: "claude",
                label: "Team",
                priority: 0,
                enabled: true,
                baseUrl: nil,
                secretRef: "keychain://akort/claude-team",
                upstreamIdentity: "claude:team",
                refreshOwner: .cliProxy,
                homePath: nil,
                generation: 12,
                accountId: "acct-claude-team",
                accountStatus: .active,
                inCooldown: false,
                activePins: 4,
                window5h: QuotaWindowRecord(id: "q-claude-5h", accountKey: "acct-claude-team", windowKey: "5h", usedFraction: 0.22, resetsAtMs: 1_734_108_000_000, measuredAtMs: 1_734_100_000_000),
                window7d: QuotaWindowRecord(id: "q-claude-7d", accountKey: "acct-claude-team", windowKey: "7d", usedFraction: 0.58, resetsAtMs: 1_734_500_000_000, measuredAtMs: 1_734_100_000_000),
                quotas: []
            ),
            AccountSourceRecord(
                id: "src-codex-north",
                revision: 3,
                kind: .custom,
                harnessKey: "codex",
                label: "North",
                priority: 1,
                enabled: true,
                baseUrl: "https://north.internal/v1",
                secretRef: nil,
                upstreamIdentity: "codex:north",
                refreshOwner: .localHarness,
                homePath: "/home/akort/.codex",
                generation: 8,
                accountId: "acct-codex-north",
                accountStatus: .active,
                inCooldown: false,
                activePins: 2,
                window5h: QuotaWindowRecord(id: "q-codex-5h", accountKey: "acct-codex-north", windowKey: "5h", usedFraction: 0.36, resetsAtMs: 1_734_102_000_000, measuredAtMs: 1_734_100_000_000),
                window7d: nil,
                quotas: []
            )
        ]
        self.modelApprovalPolicies = [
            ModelApprovalPolicyRecord(
                roleKey: "builder",
                modelKey: "gpt-6.3-astra",
                requireOwnerApproval: true,
                minRemainingQuotaPct: 25,
                policyRevision: 2
            )
        ]
        self.tabBindings = [
            BrowserTabBindingRecord(
                id: "tab-bind-atlas-docs",
                revision: 3,
                actorId: "node-map",
                missionId: "mission-atlas",
                profileId: "profile-studio",
                tabId: "tab-14",
                frameId: "frame-0",
                documentId: "doc-9",
                origin: "https://docs.example.com",
                attachment: .akortTabGroup,
                externalOriginApproval: .pending
            )
        ]
        self.designGates = [
            DesignGateRecord(
                nodeId: "node-map",
                missionId: "mission-atlas",
                state: .pending,
                artifact: DesignArtifactRecord(
                    id: "art-design-map",
                    revision: 2,
                    planId: "plan-atlas-1",
                    nodeId: "node-map",
                    source: .path("designs/map-view.png"),
                    contentDigest: "sha256:7d8f9a0c"
                ),
                nodeStructuralRevision: 4
            )
        ]
        self.designArtifacts = [
            DesignArtifactRecord(
                id: "art-design-map",
                revision: 2,
                planId: "plan-atlas-1",
                nodeId: "node-map",
                source: .path("designs/map-view.png"),
                contentDigest: "sha256:7d8f9a0c"
            )
        ]
        self.planAdoptions = [
            PlanAdoptionRecord(
                agentId: "node-map",
                nodeId: "node-map",
                adoptedAtSha: "3ab82c11",
                dirtySnapshotId: nil,
                adoptedAtMs: 1_734_090_000_000
            )
        ]
        self.threadReadGrants = [
            ThreadReadGrantRecord(
                id: "grant-atlas-root",
                revision: 1,
                threadId: "thread-atlas-root",
                missionId: "mission-atlas",
                granteeId: "node-map",
                granteeKind: .agent,
                grantedBy: "principal-owner",
                createdAtMs: 1_734_080_000_000
            )
        ]
    }

    public func fetchMissions() async -> [MissionRow] {
        [
            MissionRow(
                id: "mission-atlas",
                project: "Atlas",
                title: "Live courier tracking",
                hostBadge: "studio-mbp · LAN",
                state: pausedMissionIds.contains("mission-atlas") ? .stopped : .running,
                overlay: ReconnectingOverlay(attempt: 2, probeFailingSecondsAgo: 18),
                activeAgentCount: 6,
                updatedLabel: "14s",
                rootThreadId: "thread-atlas-root",
                pausePhase: pausedMissionIds.contains("mission-atlas") ? "Paused" : "Live"
            ),
            MissionRow(
                id: "mission-beacon",
                project: "Beacon",
                title: "Release pipeline #92",
                hostBadge: "north-box · Tailscale",
                state: pausedMissionIds.contains("mission-beacon") ? .stopped : .needsYou,
                overlay: nil,
                activeAgentCount: 3,
                updatedLabel: "2m",
                rootThreadId: "thread-beacon-root",
                pausePhase: pausedMissionIds.contains("mission-beacon") ? "Paused" : "Live"
            ),
            MissionRow(
                id: "mission-cedar",
                project: "Cedar",
                title: "Schema migration audit",
                hostBadge: "studio-mbp · LAN",
                state: pausedMissionIds.contains("mission-cedar") ? .stopped : .waiting,
                overlay: nil,
                activeAgentCount: 2,
                updatedLabel: "9m",
                rootThreadId: "thread-cedar-root",
                pausePhase: pausedMissionIds.contains("mission-cedar") ? "Paused" : "Live"
            )
        ]
    }

    public func fetchThreadMessages(threadId: String) async -> [ThreadMessage] {
        Self.fixtureThreadMessages() + (queuedMessagesByThread[threadId] ?? [])
    }

    private static func fixtureThreadMessages() -> [ThreadMessage] {
        [
            ThreadMessage(
                id: "msg-1",
                author: "Coordinator",
                roleBadge: "Root",
                body: "Split live courier tracking into Location stream ingestion and Map view rendering. Waiting on refresh cadence decision.",
                timestamp: "10:39",
                isDecision: true,
                isError: false,
                spawnSubtreeNodeId: "node-location",
                spawnLabel: "Location stream · 2 children",
                ordinal: 1,
                turnId: "turn-atlas-01"
            ),
            ThreadMessage(
                id: "msg-2",
                author: "Map view",
                roleBadge: "Worker",
                body: "Provider probe returned 503 during tile diff check. Session and account pin preserved while reconnecting.",
                timestamp: "10:42",
                isDecision: false,
                isError: true,
                spawnSubtreeNodeId: nil,
                spawnLabel: nil,
                ordinal: 2,
                attachments: [
                    AttachmentRecord(
                        id: "att-atlas-log-92",
                        mediaType: "text/plain",
                        byteSize: 32,
                        sha256: "bc0df7a45b2da0e074e0597cafeebfbfa5bd32feeef3e80da256de7b67f3cd32",
                        name: "tile-diff-503.log",
                        width: nil,
                        height: nil,
                        artifactId: "art-atlas-log-92"
                    )
                ],
                turnId: "turn-atlas-01"
            ),
            ThreadMessage(
                id: "msg-3",
                author: "Location stream",
                roleBadge: "Lead",
                body: "WebSocket frame parser verified against replay fixtures. Ready to wire 2s or 5s refresh interval once answered.",
                timestamp: "10:44",
                isDecision: false,
                isError: false,
                spawnSubtreeNodeId: nil,
                spawnLabel: nil,
                ordinal: 3,
                handoff: Self.sampleHandoffNotice,
                turnId: "turn-atlas-02"
            )
        ]
    }

    public func fetchTreeNodes(missionId: String) async -> [TreeNodeRow] {
        [
            TreeNodeRow(id: "node-root", parentId: nil, missionId: missionId, title: "Atlas Coordinator", roleLabel: "Root", depth: 0, state: .running, overlay: nil, foldedCount: 0, hasBlockingDescendant: true, threadId: "thread-atlas-root", planNodeId: "node-root"),
            TreeNodeRow(id: "node-location", parentId: "node-root", missionId: missionId, title: "Location stream", roleLabel: "Lead", depth: 1, state: .running, overlay: nil, foldedCount: 0, hasBlockingDescendant: false, threadId: "thread-location", planNodeId: "node-location"),
            TreeNodeRow(id: "node-socket", parentId: "node-location", missionId: missionId, title: "Courier frame parser", roleLabel: "Worker", depth: 2, state: .done, overlay: nil, foldedCount: 0, hasBlockingDescendant: false, threadId: "thread-socket"),
            TreeNodeRow(id: "node-map", parentId: "node-location", missionId: missionId, title: "Map view", roleLabel: "Worker", depth: 2, state: .waiting, overlay: ReconnectingOverlay(attempt: 2, probeFailingSecondsAgo: 18), foldedCount: 0, hasBlockingDescendant: true, threadId: "thread-map", planNodeId: "node-map"),
            TreeNodeRow(id: "node-cluster", parentId: "node-map", missionId: missionId, title: "Pin clustering pass", roleLabel: "Worker", depth: 3, state: .needsYou, overlay: nil, foldedCount: 0, hasBlockingDescendant: false, threadId: "thread-cluster", planNodeId: "node-cluster"),
            TreeNodeRow(id: "node-tile-cache", parentId: "node-cluster", missionId: missionId, title: "Viewport tile cache", roleLabel: "Worker", depth: 4, state: .queued, overlay: nil, foldedCount: 118, hasBlockingDescendant: false, threadId: "thread-tile-cache"),
            TreeNodeRow(id: "node-deep-verify", parentId: "node-tile-cache", missionId: missionId, title: "Offline replay check", roleLabel: "Verifier", depth: 5, state: .running, overlay: nil, foldedCount: 0, hasBlockingDescendant: false, threadId: "thread-deep-verify")
        ]
    }

    public func fetchNeedsYou() async -> [NeedsYouItem] {
        Self.fixtureNeedsYou().filter { !answeredRequestIds.contains($0.requestId) }
    }

    private static func fixtureNeedsYou() -> [NeedsYouItem] {
        [
            NeedsYouItem(
                requestId: "req-atlas-refresh",
                project: "Atlas",
                mission: "Live courier tracking",
                agent: "Map view",
                machine: "studio-mbp",
                ageLabel: "3m",
                isBlocking: true,
                title: "Choose courier map refresh interval",
                evidenceSummary: "2s keeps pins fluid on LAN; 5s halves battery draw during cellular roaming.",
                options: [
                    NeedsYouOption(id: "opt-2s", label: "2 seconds (Recommended)", isRecommended: true),
                    NeedsYouOption(id: "opt-5s", label: "5 seconds adaptive", isRecommended: false),
                    NeedsYouOption(id: "opt-manual", label: "Manual pull only", isRecommended: false)
                ],
                desktopOutcome: nil
            ),
            NeedsYouItem(
                requestId: "req-beacon-ci-92",
                project: "Beacon",
                mission: "Release pipeline #92",
                agent: "CI Verifier",
                machine: "north-box",
                ageLabel: "11m",
                isBlocking: true,
                title: "Beacon #92 failed CI check on integration-smoke",
                evidenceSummary: "2/184 tests failed in checkout_retry_test.rs after flake timeout. Logs attached by reference.",
                options: [
                    NeedsYouOption(id: "opt-rerun", label: "Re-run failed job (Recommended)", isRecommended: true),
                    NeedsYouOption(id: "opt-investigate", label: "Pause merge and inspect logs", isRecommended: false)
                ],
                desktopOutcome: nil
            ),
            NeedsYouItem(
                requestId: "req-cedar-grant",
                project: "Cedar",
                mission: "Schema migration audit",
                agent: "Migration reviewer",
                machine: "studio-mbp",
                ageLabel: "19m",
                isBlocking: false,
                title: "Confirm read-only diff export",
                evidenceSummary: "Exports SQL diff summary to artifacts directory.",
                options: [
                    NeedsYouOption(id: "opt-allow", label: "Allow once", isRecommended: true),
                    NeedsYouOption(id: "opt-deny", label: "Skip export", isRecommended: false)
                ],
                desktopOutcome: "Answered on desktop: Allow once",
                kind: .grant
            ),
            NeedsYouItem(
                requestId: "req-atlas-scarce-model",
                project: "Atlas",
                mission: "Live courier tracking",
                agent: "Coordinator",
                machine: "studio-mbp",
                ageLabel: "45s",
                isBlocking: true,
                title: "Approve scarce model gpt-6.3-astra for builder",
                evidenceSummary: "Policy requires owner approval before assigning gpt-6.3-astra to builder.",
                options: [
                    NeedsYouOption(id: "opt-allow-once", label: "Allow once", isRecommended: true),
                    NeedsYouOption(id: "opt-allow-scope", label: "Allow for this role", isRecommended: false),
                    NeedsYouOption(id: "opt-deny-model", label: "Deny", isRecommended: false)
                ],
                desktopOutcome: nil,
                kind: .modelApproval,
                modelApproval: ModelApprovalDetailRecord(
                    roleKey: "builder",
                    primaryModel: "claude-opus-4",
                    binding: ModelApprovalBindingRecord(
                        routeSpec: "role:builder/primary",
                        selectedModel: "gpt-6.3-astra",
                        reasoningEffort: "high",
                        accountId: "acct-codex-north",
                        accountGeneration: 8,
                        policyRevision: 2,
                        roleKey: "builder"
                    )
                )
            ),
            NeedsYouItem(
                requestId: "req-atlas-browser-origin",
                project: "Atlas",
                mission: "Live courier tracking",
                agent: "Map view",
                machine: "studio-mbp",
                ageLabel: "1m",
                isBlocking: true,
                title: "Approve external origin https://docs.example.com",
                evidenceSummary: "Browser tool wants to read a user-attached tab from an external origin.",
                options: [
                    NeedsYouOption(id: "opt-browser-allow-once", label: "Allow once", isRecommended: true),
                    NeedsYouOption(id: "opt-browser-allow-scope", label: "Allow for this origin", isRecommended: false),
                    NeedsYouOption(id: "opt-browser-deny", label: "Deny", isRecommended: false)
                ],
                desktopOutcome: nil,
                kind: .browserOrigin,
                browserOrigin: BrowserOriginDetailRecord(
                    binding: BrowserTabBindingRecord(
                        id: "tab-bind-atlas-docs",
                        revision: 3,
                        actorId: "node-map",
                        missionId: "mission-atlas",
                        profileId: "profile-studio",
                        tabId: "tab-14",
                        frameId: "frame-0",
                        documentId: "doc-9",
                        origin: "https://docs.example.com",
                        attachment: .akortTabGroup,
                        externalOriginApproval: .pending
                    ),
                    tool: "ReadPage",
                    targetOrigin: "https://docs.example.com",
                    summary: "Read docs page for tile diff reference."
                )
            )
        ]
    }

    nonisolated public func setChangeHandler(_ handler: (@Sendable () -> Void)?) {}

    nonisolated public var sessionEnvironmentId: String { "env-studio" }

    nonisolated public func newRequestId() -> String { UUID().uuidString.lowercased() }

    public func refreshSnapshot() async {}

    public func connectHost(envId: String) async -> Bool {
        guard pairedHosts.contains(where: { $0.envId == envId }) else { return false }
        currentEnvironmentId = envId
        return true
    }

    public func selectHost(envId: String) async -> Bool {
        if envId == currentEnvironmentId { return true }
        return await connectHost(envId: envId)
    }

    public func openMissionTree(missionId: String) async {}

    public func closeMissionTree(missionId: String) async {}

    public func openThread(threadId: String) async {}

    public func closeThread(threadId: String) async {}

    public func setOffline(_ offline: Bool) {
        isOffline = offline
    }

    public func recordLocalMessage(_ message: ThreadMessage, threadId: String) {
        queuedMessagesByThread[threadId, default: []].append(message)
    }

    public func recordLocalAnswer(requestId: String) {
        answeredRequestIds.insert(requestId)
    }

    public func sendMessage(environmentId: String, threadId: String, text: String) async throws -> ReceiptRecord {
        guard !isOffline else {
            throw AkortBridgeError.rejected(message: String(localized: "error.action_requires_online"))
        }
        let requestId = UUID().uuidString.lowercased()
        let nextOrdinal = (queuedMessagesByThread[threadId]?.last?.ordinal ?? 3) + 1
        recordLocalMessage(
            ThreadMessage(
                id: requestId,
                author: "You",
                roleBadge: "User",
                body: text,
                timestamp: "Now",
                isDecision: false,
                isError: false,
                ordinal: nextOrdinal,
                turnId: "turn-atlas-02"
            ),
            threadId: threadId
        )
        return ReceiptRecord(clientRequestId: requestId, phase: .completed, resultId: requestId)
    }

    private func isKnownThread(_ threadId: String) async -> Bool {
        for mission in await fetchMissions() {
            if mission.rootThreadId == threadId { return true }
            let nodes = await fetchTreeNodes(missionId: mission.id)
            if nodes.contains(where: { $0.threadId == threadId }) { return true }
        }
        return false
    }

    public func queueDraft(environmentId: String, threadId: String, text: String, clientRequestId: String) async throws {
        guard await isKnownThread(threadId) else {
            throw AkortBridgeError.bridgeFailure(message: String(localized: "error.queue_mission_unknown"))
        }
        outbox.append(PendingOutboxItem(clientRequestId: clientRequestId, threadId: threadId, body: text, createdAtLabel: "Pending on this device"))
    }

    public func deliverDraft(environmentId: String, clientRequestId: String) async throws -> ReceiptRecord {
        if isOffline {
            return ReceiptRecord(clientRequestId: clientRequestId, phase: .pendingOffline)
        }
        guard let index = outbox.firstIndex(where: { $0.clientRequestId == clientRequestId }) else {
            throw AkortBridgeError.bridgeFailure(message: "Message \(clientRequestId) was discarded before it was sent")
        }
        let draft = outbox.remove(at: index)
        recordLocalMessage(
            ThreadMessage(id: clientRequestId, author: "You", roleBadge: "Queued", body: draft.body, timestamp: "Now", isDecision: false, isError: false),
            threadId: draft.threadId
        )
        return ReceiptRecord(clientRequestId: clientRequestId, phase: .accepted, resultId: clientRequestId)
    }

    public func steerAgent(agentId: String, turnId: String, method: SteerMethod, text: String?, promoteItemId: String?) async throws -> ReceiptRecord {
        guard !isOffline else {
            throw AkortBridgeError.rejected(message: String(localized: "error.action_requires_online"))
        }
        let requestId = UUID().uuidString.lowercased()
        guard !agentId.isEmpty, !turnId.isEmpty else {
            return ReceiptRecord(clientRequestId: requestId, phase: .rejected, issueCode: "stale_turn")
        }
        if let text, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
            let threadId = (await fetchTreeNodes(missionId: "mission-atlas")).first(where: { $0.id == agentId })?.threadId ?? "thread-atlas-root"
            let nextOrdinal = (queuedMessagesByThread[threadId]?.last?.ordinal ?? 3) + 1
            let badge = method == .safeRestart ? "Steer · Safe restart" : "Steer"
            recordLocalMessage(
                ThreadMessage(
                    id: requestId,
                    author: "You",
                    roleBadge: badge,
                    body: text,
                    timestamp: "Now",
                    isDecision: false,
                    isError: false,
                    ordinal: nextOrdinal,
                    turnId: turnId
                ),
                threadId: threadId
            )
        }
        _ = promoteItemId
        return ReceiptRecord(clientRequestId: requestId, phase: .completed, resultId: agentId)
    }

    public func stopAgent(agentId: String, turnId: String) async throws -> ReceiptRecord {
        guard !isOffline else {
            throw AkortBridgeError.rejected(message: String(localized: "error.action_requires_online"))
        }
        let requestId = UUID().uuidString.lowercased()
        guard !agentId.isEmpty, !turnId.isEmpty else {
            return ReceiptRecord(clientRequestId: requestId, phase: .rejected, issueCode: "stale_turn")
        }
        stoppedAgentIds.insert(agentId)
        return ReceiptRecord(clientRequestId: requestId, phase: .completed, resultId: agentId)
    }

    public func pauseMission(missionId: String) async throws -> ReceiptRecord {
        guard !isOffline else {
            throw AkortBridgeError.rejected(message: String(localized: "error.action_requires_online"))
        }
        let requestId = UUID().uuidString.lowercased()
        pausedMissionIds.insert(missionId)
        return ReceiptRecord(clientRequestId: requestId, phase: .completed, resultId: missionId)
    }

    public func resumeMission(missionId: String) async throws -> ReceiptRecord {
        guard !isOffline else {
            throw AkortBridgeError.rejected(message: String(localized: "error.action_requires_online"))
        }
        let requestId = UUID().uuidString.lowercased()
        pausedMissionIds.remove(missionId)
        return ReceiptRecord(clientRequestId: requestId, phase: .completed, resultId: missionId)
    }

    public func revokeDevice(deviceId: String) async throws -> ReceiptRecord {
        guard !isOffline else {
            throw AkortBridgeError.rejected(message: String(localized: "error.action_requires_online"))
        }
        let requestId = UUID().uuidString.lowercased()
        if let idx = pairedDevices.firstIndex(where: { $0.id == deviceId }) {
            let current = pairedDevices[idx]
            pairedDevices[idx] = PairedDeviceRecord(
                id: current.id,
                revision: current.revision + 1,
                label: current.label,
                principalId: current.principalId,
                platformKey: current.platformKey,
                pairedAtMs: current.pairedAtMs,
                lastSeenMs: current.lastSeenMs,
                revoked: true
            )
            return ReceiptRecord(clientRequestId: requestId, phase: .completed, resultId: deviceId)
        }
        return ReceiptRecord(clientRequestId: requestId, phase: .rejected, issueCode: "not_found")
    }

    public func suspend() async throws {
        suspended = true
    }

    public func resume() async throws {
        suspended = false
    }

    public func isSuspended() async -> Bool {
        suspended
    }

    public func registerPushToken(platform: PushPlatform, token: String, privacy: PushPrivacy) async throws -> ReceiptRecord {
        let requestId = UUID().uuidString.lowercased()
        guard !token.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            throw AkortBridgeError.invalidArgument(message: "push token must not be empty")
        }
        registeredPushTokens[platform] = (token: token, privacy: privacy)
        return ReceiptRecord(clientRequestId: requestId, phase: .completed, resultId: platform.rawValue)
    }

    public func unregisterPushToken(platform: PushPlatform?) async throws -> ReceiptRecord {
        let requestId = UUID().uuidString.lowercased()
        if let platform {
            registeredPushTokens.removeValue(forKey: platform)
        } else {
            registeredPushTokens.removeAll()
        }
        return ReceiptRecord(clientRequestId: requestId, phase: .completed)
    }

    nonisolated public func parseDeepLink(url: String) throws -> DeepLinkTarget {
        try AkortDeepLinkParser.parse(url: url)
    }

    public func listTranscriptPage(
        threadId: String,
        pageSize: UInt32,
        pageToken: String,
        afterOrdinal: UInt64?,
        tail: UInt32?,
        maxTokens: UInt32?,
        maxItems: UInt32?
    ) async -> TranscriptPageRecord {
        var items = await fetchThreadMessages(threadId: threadId)
        if let afterOrdinal {
            items = items.filter { $0.ordinal > afterOrdinal }
        }
        let offset = Int(pageToken) ?? 0
        let limit = Int(max(1, min(pageSize, maxItems ?? pageSize)))
        let slice = Array(items.dropFirst(max(0, offset)).prefix(limit))
        let hasMore = offset + slice.count < items.count
        _ = tail
        _ = maxTokens
        return TranscriptPageRecord(
            items: slice,
            nextPageToken: hasMore ? String(offset + slice.count) : "",
            hasMore: hasMore,
            truncated: hasMore,
            nextAfterOrdinal: slice.last?.ordinal
        )
    }

    public func listMissionsPage(projectId: String?, pageSize: UInt32, pageToken: String) async -> MissionsPageRecord {
        var rows = await fetchMissions()
        if let projectId, !projectId.isEmpty {
            rows = rows.filter { $0.project == projectId }
        }
        let offset = Int(pageToken) ?? 0
        let limit = Int(max(1, pageSize))
        let slice = Array(rows.dropFirst(max(0, offset)).prefix(limit))
        let hasMore = offset + slice.count < rows.count
        return MissionsPageRecord(rows: slice, nextPageToken: hasMore ? String(offset + slice.count) : "", hasMore: hasMore)
    }

    public func listRequestsPage(missionId: String?, pageSize: UInt32, pageToken: String) async -> RequestsPageRecord {
        var rows = await fetchNeedsYou()
        if let missionId, !missionId.isEmpty {
            rows = rows.filter { $0.mission == missionId }
        }
        let offset = Int(pageToken) ?? 0
        let limit = Int(max(1, pageSize))
        let slice = Array(rows.dropFirst(max(0, offset)).prefix(limit))
        let hasMore = offset + slice.count < rows.count
        return RequestsPageRecord(rows: slice, nextPageToken: hasMore ? String(offset + slice.count) : "", hasMore: hasMore)
    }

    public func listDevicesPage(pageSize: UInt32, pageToken: String) async -> DevicesPageRecord {
        let offset = Int(pageToken) ?? 0
        let limit = Int(max(1, pageSize))
        let slice = Array(pairedDevices.dropFirst(max(0, offset)).prefix(limit))
        let hasMore = offset + slice.count < pairedDevices.count
        return DevicesPageRecord(rows: slice, nextPageToken: hasMore ? String(offset + slice.count) : "", hasMore: hasMore)
    }

    public func listMarkersPage(threadId: String, pageToken: String?) async -> MarkersPageRecord {
        _ = threadId
        _ = pageToken
        return MarkersPageRecord(rows: [], complete: true, nextPageToken: nil)
    }

    public func answerRequest(requestId: String, answer: String, optionKey: String?) async throws -> ReceiptRecord {
        let clientRequestId = UUID().uuidString.lowercased()
        guard let item = await fetchNeedsYou().first(where: { $0.requestId == requestId }) else {
            return ReceiptRecord(clientRequestId: clientRequestId, phase: .rejected, issueCode: "not_found")
        }
        guard item.desktopOutcome == nil else {
            return ReceiptRecord(clientRequestId: clientRequestId, phase: .rejected, issueCode: "already_resolved")
        }
        answeredRequestIds.insert(requestId)
        return ReceiptRecord(clientRequestId: clientRequestId, phase: .completed, resultId: requestId)
    }

    public func fetchOutbox() async -> [PendingOutboxItem] {
        outbox
    }

    public func refreshHarnessCapabilities(harnessKey: String) async -> HarnessCapabilityRow? {
        await fetchCapabilities().first { $0.id == harnessKey }
    }

    public func fetchMachines() async -> [SovereignMachine] {
        [
            SovereignMachine(id: "env-studio", name: "studio-mbp", transport: .lan, latencyMs: 4, lastContact: "2s ago", loadSummary: "Load 1.4 · 48% RAM", activeRoots: 2, staleInterval: "15s", isConnected: true, isCurrent: true),
            SovereignMachine(id: "env-north", name: "north-box", transport: .tailscale, latencyMs: 28, lastContact: "6s ago", loadSummary: "Load 2.1 · 61% RAM", activeRoots: 1, staleInterval: "30s", isConnected: true, isCurrent: false),
            SovereignMachine(id: "env-ssh-gpu", name: "gpu-rack-01", transport: .ssh, latencyMs: 41, lastContact: "12s ago", loadSummary: "Load 0.8 · VRAM 62%", activeRoots: 0, staleInterval: "60s", isConnected: true, isCurrent: false),
            SovereignMachine(id: "env-relay", name: "home-relay", transport: .selfHostedRelay, latencyMs: 54, lastContact: "1m ago", loadSummary: "Load 0.3 · Standby", activeRoots: 0, staleInterval: "60s", isConnected: false, isCurrent: false)
        ]
    }

    public func fetchCapabilities() async -> [HarnessCapabilityRow] {
        [
            HarnessCapabilityRow(id: "claude", name: "Claude", statusLabel: "Connected", fields: [.supported, .supported, .supported, .supported, .supported, .supported, .supported, .supported]),
            HarnessCapabilityRow(id: "codex", name: "Codex", statusLabel: "Connected", fields: [.supported, .supported, .supported, .supported, .supported, .supported, .supported, .partial]),
            HarnessCapabilityRow(id: "antigravity", name: "Antigravity", statusLabel: "Connected", fields: [.supported, .supported, .supported, .supported, .supported, .supported, .supported, .supported]),
            HarnessCapabilityRow(id: "opencode", name: "OpenCode", statusLabel: "Connected", fields: [.supported, .supported, .partial, .supported, .partial, .supported, .partial, .supported]),
            HarnessCapabilityRow(id: "local-v1", name: "Local /v1 (vLLM · Studio)", statusLabel: "Connected", fields: [.supported, .supported, .partial, .partial, .partial, .supported, .unavailable, .partial]),
            HarnessCapabilityRow(id: "custom-acp", name: "Custom ACP", statusLabel: "Disabled", fields: [.supported, .partial, .unavailable, .unknown, .partial, .unavailable, .unavailable, .unknown])
        ]
    }

    public func fetchAccounts() async -> [AccountRecord] {
        accounts
    }

    public func fetchFallbackPolicy() async -> FallbackPolicy {
        fallbackPolicy
    }

    public func fetchRecoveryBatch() async -> RecoveryBatch? {
        batch
    }

    public func listRecoveryLeads(recoveryId: String, pageToken: String?) async -> RecoveryLeadPage {
        RecoveryLeadPage(leads: leads, pageInfo: PageInfo(nextPageToken: nil, hasMore: false))
    }

    public func resumeAll(recoveryId: String, leadIds: [String], idempotencyKey: String) async -> ResumeAllResponse {
        let sorted = Array(Set(leadIds)).sorted()
        var outcomes: [RecoveryLeadOutcome] = []
        for idx in leads.indices {
            if sorted.contains(leads[idx].leadId), leads[idx].unresolved, leads[idx].eligible {
                let outcome = RecoveryLeadOutcome(leadId: leads[idx].leadId, status: .resumed, detail: "Resumed cleanly")
                leads[idx] = RecoveryLeadEntry(
                    leadId: leads[idx].leadId,
                    title: leads[idx].title,
                    missionName: leads[idx].missionName,
                    unresolved: false,
                    eligible: false,
                    lastOutcome: outcome
                )
                outcomes.append(outcome)
            }
        }
        outcomesByKey[idempotencyKey] = outcomes
        let remaining = UInt32(leads.filter(\.unresolved).count)
        batch = RecoveryBatch(
            recoveryId: batch.recoveryId,
            revision: batch.revision + 1,
            createdAtMs: batch.createdAtMs,
            totalLeads: batch.totalLeads,
            unresolvedCount: remaining
        )
        return ResumeAllResponse(
            recoveryId: recoveryId,
            outcomes: outcomes,
            pageInfo: PageInfo(nextPageToken: nil, hasMore: false),
            remainingUnresolved: remaining
        )
    }

    public func listRecoveryOutcomes(recoveryId: String, idempotencyKey: String, pageToken: String?) async -> ResumeAllResponse {
        let outcomes = outcomesByKey[idempotencyKey] ?? []
        return ResumeAllResponse(
            recoveryId: recoveryId,
            outcomes: outcomes,
            pageInfo: PageInfo(nextPageToken: nil, hasMore: false),
            remainingUnresolved: UInt32(leads.filter(\.unresolved).count)
        )
    }

    public func setAccountStatus(_ request: SetAccountStatusRequest) async -> AccountRecord? {
        guard let idx = accounts.firstIndex(where: { $0.id == request.accountId }) else { return nil }
        let current = accounts[idx]
        let nextStatus: AccountLifecycleStatus
        let nextPins: Int
        switch (request.status, request.drainPolicy) {
        case (.disconnected, .keepPins) where current.activePins > 0:
            nextStatus = .draining
            nextPins = current.activePins
        case (.disconnected, .forceMigratePins):
            nextStatus = .disconnected
            nextPins = 0
        default:
            nextStatus = request.status
            nextPins = current.activePins
        }
        let updated = AccountRecord(
            id: current.id,
            harnessId: current.harnessId,
            harnessName: current.harnessName,
            label: current.label,
            status: nextStatus,
            activePins: nextPins,
            pinGeneration: current.pinGeneration + 1,
            headroomSummary: current.headroomSummary,
            resetFiveHour: current.resetFiveHour,
            resetWeekly: current.resetWeekly,
            sampleAge: "just now",
            rolloverNote: request.drainPolicy == .forceMigratePins ? "Pins force-migrated" : current.rolloverNote,
            localSlotsSummary: current.localSlotsSummary
        )
        accounts[idx] = updated
        return updated
    }

    public func setFallbackPolicy(_ policy: FallbackPolicy) async -> FallbackPolicy {
        let updated = policy.withRevision(fallbackPolicy.revision + 1)
        fallbackPolicy = updated
        return updated
    }

    public func refreshAccountSources() async -> [AccountSourceRecord] {
        accountSources.sorted { $0.priority < $1.priority }
    }

    public func addAccountSource(_ input: AccountSourceInput) async -> AccountSourceRecord? {
        let id = input.id.flatMap { $0.isEmpty ? nil : $0 } ?? "src-\(UUID().uuidString.lowercased())"
        let record = AccountSourceRecord(
            id: id,
            revision: max(input.revision, 1),
            kind: input.kind,
            harnessKey: input.harnessKey,
            label: input.label,
            priority: input.priority,
            enabled: input.enabled,
            baseUrl: input.baseUrl,
            secretRef: input.secretRef,
            upstreamIdentity: input.upstreamIdentity,
            refreshOwner: input.refreshOwner,
            homePath: input.homePath,
            generation: max(input.generation, 1),
            accountId: nil,
            accountStatus: nil,
            inCooldown: nil,
            activePins: 0,
            window5h: nil,
            window7d: nil,
            quotas: []
        )
        accountSources.append(record)
        return record
    }

    public func updateAccountSource(_ input: AccountSourceInput) async -> AccountSourceRecord? {
        guard let id = input.id, let idx = accountSources.firstIndex(where: { $0.id == id }) else { return nil }
        let current = accountSources[idx]
        let updated = AccountSourceRecord(
            id: current.id,
            revision: current.revision + 1,
            kind: input.kind,
            harnessKey: input.harnessKey,
            label: input.label,
            priority: input.priority,
            enabled: input.enabled,
            baseUrl: input.baseUrl,
            secretRef: input.secretRef,
            upstreamIdentity: input.upstreamIdentity,
            refreshOwner: input.refreshOwner,
            homePath: input.homePath,
            generation: current.generation + 1,
            accountId: current.accountId,
            accountStatus: current.accountStatus,
            inCooldown: current.inCooldown,
            activePins: current.activePins,
            window5h: current.window5h,
            window7d: current.window7d,
            quotas: current.quotas
        )
        accountSources[idx] = updated
        return updated
    }

    public func setAccountSourceEnabled(sourceId: String, enabled: Bool) async -> AccountSourceRecord? {
        guard let idx = accountSources.firstIndex(where: { $0.id == sourceId }) else { return nil }
        let current = accountSources[idx]
        let updated = AccountSourceRecord(
            id: current.id,
            revision: current.revision + 1,
            kind: current.kind,
            harnessKey: current.harnessKey,
            label: current.label,
            priority: current.priority,
            enabled: enabled,
            baseUrl: current.baseUrl,
            secretRef: current.secretRef,
            upstreamIdentity: current.upstreamIdentity,
            refreshOwner: current.refreshOwner,
            homePath: current.homePath,
            generation: current.generation,
            accountId: current.accountId,
            accountStatus: current.accountStatus,
            inCooldown: current.inCooldown,
            activePins: current.activePins,
            window5h: current.window5h,
            window7d: current.window7d,
            quotas: current.quotas
        )
        accountSources[idx] = updated
        return updated
    }

    public func removeAccountSource(sourceId: String) async -> Bool {
        let before = accountSources.count
        accountSources.removeAll { $0.id == sourceId }
        return accountSources.count != before
    }

    public func reorderAccountSources(harnessKey: String, sourceIds: [String]) async -> [AccountSourceRecord] {
        let ordered = sourceIds.reduce(into: [String: UInt32]()) { partial, id in
            partial[id] = UInt32(partial.count)
        }
        var next = accountSources
        for idx in next.indices where next[idx].harnessKey == harnessKey {
            guard let priority = ordered[next[idx].id] else { continue }
            let current = next[idx]
            next[idx] = AccountSourceRecord(
                id: current.id,
                revision: current.revision + 1,
                kind: current.kind,
                harnessKey: current.harnessKey,
                label: current.label,
                priority: priority,
                enabled: current.enabled,
                baseUrl: current.baseUrl,
                secretRef: current.secretRef,
                upstreamIdentity: current.upstreamIdentity,
                refreshOwner: current.refreshOwner,
                homePath: current.homePath,
                generation: current.generation,
                accountId: current.accountId,
                accountStatus: current.accountStatus,
                inCooldown: current.inCooldown,
                activePins: current.activePins,
                window5h: current.window5h,
                window7d: current.window7d,
                quotas: current.quotas
            )
        }
        accountSources = next
        return accountSources.sorted { $0.priority < $1.priority }
    }

    public func fetchModelApprovalPolicies() async -> [ModelApprovalPolicyRecord] {
        modelApprovalPolicies
    }

    public func approveModel(requestId: String, binding: ModelApprovalBindingRecord) async -> Bool {
        guard ShadowAkortMobileClient.knownRequestIds.contains(requestId) else { return false }
        answeredRequestIds.insert(requestId)
        return true
    }

    public func denyModel(requestId: String) async -> Bool {
        guard ShadowAkortMobileClient.knownRequestIds.contains(requestId) else { return false }
        answeredRequestIds.insert(requestId)
        return true
    }

    public func fetchModelApprovalPolicy(roleKey: String, modelKey: String) async -> ModelApprovalPolicyRecord? {
        modelApprovalPolicies.first { $0.roleKey == roleKey && $0.modelKey == modelKey }
    }

    public func saveModelApprovalPolicy(_ policy: ModelApprovalPolicyRecord) async -> ModelApprovalPolicyRecord? {
        let updated = ModelApprovalPolicyRecord(
            roleKey: policy.roleKey,
            modelKey: policy.modelKey,
            requireOwnerApproval: policy.requireOwnerApproval,
            minRemainingQuotaPct: policy.minRemainingQuotaPct,
            policyRevision: max(policy.policyRevision, (modelApprovalPolicies.first { $0.roleKey == policy.roleKey && $0.modelKey == policy.modelKey }?.policyRevision ?? 0) + 1)
        )
        if let idx = modelApprovalPolicies.firstIndex(where: { $0.roleKey == policy.roleKey && $0.modelKey == policy.modelKey }) {
            modelApprovalPolicies[idx] = updated
        } else {
            modelApprovalPolicies.append(updated)
        }
        return updated
    }

    public func answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision) async -> Bool {
        guard ShadowAkortMobileClient.knownRequestIds.contains(requestId) else { return false }
        for idx in tabBindings.indices {
            let current = tabBindings[idx]
            let approval: ExternalOriginApproval
            switch decision {
            case .allowOnce, .allowScope:
                approval = .approved
            case .deny:
                approval = .denied
            }
            tabBindings[idx] = BrowserTabBindingRecord(
                id: current.id,
                revision: current.revision + 1,
                actorId: current.actorId,
                missionId: current.missionId,
                profileId: current.profileId,
                tabId: current.tabId,
                frameId: current.frameId,
                documentId: current.documentId,
                origin: current.origin,
                attachment: current.attachment,
                externalOriginApproval: approval
            )
        }
        answeredRequestIds.insert(requestId)
        return true
    }

    public func refreshTabBindings() async -> [BrowserTabBindingRecord] {
        tabBindings
    }

    public func fetchArtifact(artifactId: String, expectedSha256: String, maxBytes: UInt64) async throws -> ArtifactBytesResult {
        guard maxBytes > 0, maxBytes <= maxMobileArtifactBytes else {
            throw AkortBridgeError.invalidArgument(message: "maxBytes must be between 1 and \(maxMobileArtifactBytes)")
        }
        guard let artifact = artifactFixtures[artifactId] else {
            throw AkortBridgeError.notFound(message: "artifact \(artifactId)")
        }
        guard artifact.totalBytes <= maxBytes else {
            throw AkortBridgeError.artifactTooLarge(message: "artifact is \(artifact.totalBytes) bytes; cap is \(maxBytes)")
        }
        guard artifact.sha256.caseInsensitiveCompare(expectedSha256) == .orderedSame else {
            throw AkortBridgeError.conflict(message: "artifact sha256 does not match the expected digest")
        }
        return artifact
    }

    nonisolated public func latestHandoff(threadId: String) -> HandoffNoticeRecord? {
        if threadId == "thread-atlas-root" {
            return Self.sampleHandoffNotice
        }
        return nil
    }

    public func switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy) async -> Bool {
        !agentId.isEmpty && !target.harnessKey.isEmpty
    }

    public func restartAgent(agentId: String, contextPolicy: ContextPolicy) async -> Bool {
        !agentId.isEmpty
    }

    public func failbackAgent(agentId: String, pinGeneration: UInt64) async -> Bool {
        !agentId.isEmpty && pinGeneration > 0
    }

    public func handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: UInt64) async -> Bool {
        !missionId.isEmpty && !destinationEnvironmentId.isEmpty && handoffFence > 0
    }

    public func fetchDesignGates() async -> [DesignGateRecord] {
        designGates
    }

    public func fetchDesignArtifacts() async -> [DesignArtifactRecord] {
        designArtifacts
    }

    public func refreshDesignGate(nodeId: String) async -> DesignGateRecord? {
        if let idx = designGates.firstIndex(where: { $0.nodeId == nodeId }) {
            let current = designGates[idx]
            let updated = DesignGateRecord(
                nodeId: current.nodeId,
                missionId: current.missionId,
                state: current.state,
                artifact: current.artifact,
                decidedBy: current.decidedBy,
                reason: current.reason,
                decidedAtMs: current.decidedAtMs,
                nodeStructuralRevision: nodeId == "node-map" ? 4 : nil
            )
            designGates[idx] = updated
            return updated
        }
        return nil
    }

    public func approveDesign(nodeId: String, reviewedStructuralRevision: UInt64, artifactRevision: UInt64, contentDigest: String) async -> Bool {
        guard let gate = designGates.first(where: { $0.nodeId == nodeId }),
              let structural = gate.nodeStructuralRevision,
              structural == reviewedStructuralRevision,
              let artifact = gate.artifact,
              artifact.revision == artifactRevision,
              artifact.contentDigest == contentDigest else {
            return false
        }
        updateDesignGate(nodeId: nodeId, state: .approved, decidedBy: "Owner", reason: nil, decidedAtMs: 1_734_101_000_000)
        return true
    }

    public func reviseDesign(nodeId: String, reviewedStructuralRevision: UInt64, artifactRevision: UInt64, feedback: String) async -> Bool {
        guard let gate = designGates.first(where: { $0.nodeId == nodeId }),
              let structural = gate.nodeStructuralRevision,
              structural == reviewedStructuralRevision,
              let artifact = gate.artifact,
              artifact.revision == artifactRevision,
              !feedback.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return false
        }
        updateDesignGate(nodeId: nodeId, state: .revise, decidedBy: "Owner", reason: feedback, decidedAtMs: 1_734_101_000_000)
        return true
    }

    public func waiveDesignGate(nodeId: String, reviewedStructuralRevision: UInt64, reason: String) async -> Bool {
        guard let gate = designGates.first(where: { $0.nodeId == nodeId }),
              let structural = gate.nodeStructuralRevision,
              structural == reviewedStructuralRevision,
              !reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return false
        }
        updateDesignGate(nodeId: nodeId, state: .waived, decidedBy: "Owner", reason: reason, decidedAtMs: 1_734_101_000_000)
        return true
    }

    private func updateDesignGate(nodeId: String, state: DesignGateState, decidedBy: String?, reason: String?, decidedAtMs: Int64?) {
        guard let idx = designGates.firstIndex(where: { $0.nodeId == nodeId }) else { return }
        let current = designGates[idx]
        designGates[idx] = DesignGateRecord(
            nodeId: current.nodeId,
            missionId: current.missionId,
            state: state,
            artifact: current.artifact,
            decidedBy: decidedBy,
            reason: reason,
            decidedAtMs: decidedAtMs,
            nodeStructuralRevision: current.nodeStructuralRevision
        )
    }

    public func fetchPlanAdoptions() async -> [PlanAdoptionRecord] {
        planAdoptions
    }

    public func adoptAgent(nodeId: String, agentId: String) async -> Bool {
        let adoption = PlanAdoptionRecord(
            agentId: agentId,
            nodeId: nodeId,
            adoptedAtSha: "3ab82c11",
            dirtySnapshotId: nil,
            adoptedAtMs: 1_734_102_000_000
        )
        if let idx = planAdoptions.firstIndex(where: { $0.nodeId == nodeId }) {
            planAdoptions[idx] = adoption
        } else {
            planAdoptions.append(adoption)
        }
        return true
    }

    public func inspectLane(nodeId: String) async -> LaneInspectionRecord? {
        guard nodeId == "node-map" || nodeId == "node-location" || nodeId == "node-root" else { return nil }
        return LaneInspectionRecord(
            nodeId: nodeId,
            missionId: "mission-atlas",
            untriagedCount: nodeId == "node-map" ? 2 : 0,
            blockingOpenCount: nodeId == "node-map" ? 1 : 0,
            reviewRounds: nodeId == "node-map" ? 2 : 1,
            verdict: nodeId == "node-map" ? "Revise" : "Approved",
            reviewedSha: "3ab82c11",
            adoption: planAdoptions.first { $0.nodeId == nodeId },
            nodeStructuralRevision: nodeId == "node-map" ? 5 : 2
        )
    }

    public func refreshThreadReadGrants() async -> [ThreadReadGrantRecord] {
        threadReadGrants
    }

    public func createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind) async -> Bool {
        guard !threadId.isEmpty, !granteeId.isEmpty else { return false }
        let missionId = await fetchMissions().first(where: { $0.rootThreadId == threadId })?.id ?? "mission-atlas"
        let record = ThreadReadGrantRecord(
            id: "grant-\(UUID().uuidString.lowercased())",
            revision: 1,
            threadId: threadId,
            missionId: missionId,
            granteeId: granteeId,
            granteeKind: granteeKind,
            grantedBy: "principal-owner",
            createdAtMs: 1_734_103_000_000
        )
        threadReadGrants.append(record)
        return true
    }

    public func revokeThreadReadGrant(grantId: String) async -> Bool {
        guard let idx = threadReadGrants.firstIndex(where: { $0.id == grantId }) else { return false }
        let current = threadReadGrants[idx]
        threadReadGrants[idx] = ThreadReadGrantRecord(
            id: current.id,
            revision: current.revision + 1,
            threadId: current.threadId,
            missionId: current.missionId,
            granteeId: current.granteeId,
            granteeKind: current.granteeKind,
            grantedBy: current.grantedBy,
            createdAtMs: current.createdAtMs,
            revokedAtMs: 1_734_103_500_000,
            revokedBy: "principal-owner"
        )
        return true
    }

    public func fetchDelegationEfficiency() async -> DelegationEfficiencyRecord? {
        DelegationEfficiencyRecord(
            actualTotalTokens: 184_200,
            actualInputTokens: 121_400,
            actualCachedTokens: 64_800,
            actualCostMicros: 1_820_000,
            hasCostData: true,
            pricedSampleCount: 42,
            totalSampleCount: 42,
            allSamplesPriced: true,
            usagePagesComplete: true,
            activeAgentCount: 4,
            estimatedSingleThreadTokens: 312_000,
            estimatedSingleThreadCostMicros: 2_940_000,
            inputTokenSavingsPct: 27,
            plannedLaneCount: 3,
            plannedReviewedCount: 2,
            plannedFirstPassCount: 2,
            plannedFirstPassPct: 67,
            plannedAvgRoundsTenths: 12,
            adhocLaneCount: 1,
            adhocReviewedCount: 1,
            adhocFirstPassCount: 1,
            adhocFirstPassPct: 100,
            adhocAvgRoundsTenths: 10,
            resolvedSpecDecisions: 6,
            openSpecDecisions: 1,
            precodeSpecCatches: 3,
            deltaReviewSaves: 2,
            fileLockCollisions: 0
        )
    }

    public func fetchMissionRoiSummaries() async -> [MissionRoiSummaryRecord] {
        [
            MissionRoiSummaryRecord(
                missionId: "mission-atlas",
                observedCostMicros: 1_820_000,
                coordinatorCostMicros: 420_000,
                routingSavingsMicros: 610_000,
                contextCounterfactualLowMicros: 2_100_000,
                contextCounterfactualMidMicros: 2_450_000,
                contextCounterfactualHighMicros: 2_900_000,
                compactionsObserved: 2,
                compactionsAvoided200k: 1,
                specCatches: 3,
                specSpendMicros: 140_000,
                repoMedianFixRoundMicros: 280_000,
                repoFixRoundSampleCount: 12,
                pairedDeltaReviewSavingsPct: 18.5,
                fileLockConflictsPrevented: 0,
                pairedCostMicros: 1_610_000
            )
        ]
    }

    public func refreshMissionRoi(missionId: String) async -> MissionRoiSummaryRecord? {
        let all = await fetchMissionRoiSummaries()
        if let match = all.first(where: { $0.missionId == missionId }) { return match }
        return MissionRoiSummaryRecord(
            missionId: missionId,
            observedCostMicros: 0,
            coordinatorCostMicros: 0,
            routingSavingsMicros: 0,
            contextCounterfactualLowMicros: 0,
            contextCounterfactualMidMicros: 0,
            contextCounterfactualHighMicros: 0,
            compactionsObserved: 0,
            compactionsAvoided200k: 0,
            specCatches: 0,
            specSpendMicros: 0,
            repoMedianFixRoundMicros: nil,
            repoFixRoundSampleCount: 0,
            pairedDeltaReviewSavingsPct: nil,
            fileLockConflictsPrevented: 0,
            pairedCostMicros: 0
        )
    }

    public func refreshDocs(projectId: String, kind: DocKind?) async -> [DocMetaRecord] {
        _ = projectId
        if let kind {
            return docsCatalog.filter { $0.kind == kind }
        }
        return docsCatalog
    }

    public func searchDocs(projectId: String, query: String, kind: DocKind?) async -> [DocSectionHitRecord] {
        _ = projectId
        let needle = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        let matches = docsCatalog.filter { doc in
            if let kind, doc.kind != kind { return false }
            guard !needle.isEmpty else { return true }
            return doc.title.lowercased().contains(needle)
                || doc.summary.lowercased().contains(needle)
                || doc.tags.contains { $0.lowercased().contains(needle) }
        }
        return matches.map { doc in
            DocSectionHitRecord(
                docId: doc.id,
                relPath: doc.relPath,
                heading: doc.title,
                snippet: doc.summary,
                score: 1.0,
                sectionSlug: doc.id,
                tokenEstimate: doc.tokenEstimate
            )
        }
    }

    public func readDoc(projectId: String, docId: String, tocOnly: Bool, section: String?) async -> DocReadResultRecord? {
        _ = projectId
        _ = section
        guard let meta = docsCatalog.first(where: { $0.id == docId }) else { return nil }
        let toc = [
            DocTocEntryRecord(heading: meta.title, level: 1, tokenEstimate: meta.tokenEstimate),
            DocTocEntryRecord(heading: "Invariants", level: 2, tokenEstimate: 120)
        ]
        let content: DocContent = tocOnly ? .toc(toc) : .body("# \(meta.title)\n\n\(meta.summary)")
        return DocReadResultRecord(meta: meta, content: content)
    }

    public func refreshStaleDocs(projectId: String) async -> [DocMetaRecord] {
        _ = projectId
        return docsCatalog.filter(\.stale)
    }

    public func docsForFiles(projectId: String, paths: [String]) async -> DocsForFilesResultRecord {
        _ = projectId
        let matches = docsCatalog.filter { doc in
            paths.contains { path in
                doc.ownsPaths.contains { prefix in path.hasPrefix(prefix) || prefix == path }
            }
        }
        return DocsForFilesResultRecord(rows: matches, truncated: false)
    }

    public func markDocVerified(projectId: String, docId: String, commit: String) async -> Bool {
        _ = projectId
        guard let idx = docsCatalog.firstIndex(where: { $0.id == docId }) else { return false }
        let current = docsCatalog[idx]
        docsCatalog[idx] = DocMetaRecord(
            id: current.id,
            kind: current.kind,
            title: current.title,
            summary: current.summary,
            ownsPaths: current.ownsPaths,
            tags: current.tags,
            lastVerifiedCommit: commit,
            stale: false,
            staleFiles: [],
            tokenEstimate: current.tokenEstimate,
            revision: current.revision + 1,
            relPath: current.relPath
        )
        return true
    }

    public func upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: UInt64) async -> Bool {
        _ = projectId
        let trimmedPath = relPath.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmedPath.isEmpty else { return false }
        if let idx = docsCatalog.firstIndex(where: { $0.relPath == trimmedPath }) {
            let current = docsCatalog[idx]
            guard expectedRevision == 0 || current.revision == expectedRevision else { return false }
            docsCatalog[idx] = DocMetaRecord(
                id: current.id,
                kind: current.kind,
                title: current.title,
                summary: String(markdown.prefix(160)),
                ownsPaths: current.ownsPaths,
                tags: current.tags,
                lastVerifiedCommit: current.lastVerifiedCommit,
                stale: false,
                staleFiles: [],
                tokenEstimate: UInt64(max(1, markdown.count / 4)),
                revision: current.revision + 1,
                relPath: trimmedPath
            )
            return true
        }
        let docId = trimmedPath.replacingOccurrences(of: "/", with: "-")
        docsCatalog.append(
            DocMetaRecord(
                id: docId,
                kind: .domain,
                title: trimmedPath,
                summary: String(markdown.prefix(160)),
                tokenEstimate: UInt64(max(1, markdown.count / 4)),
                revision: 1,
                relPath: trimmedPath
            )
        )
        return true
    }

    public func rebuildDocsIndex(projectId: String) async -> Bool {
        _ = projectId
        return true
    }

    public func refreshUpdateStatus() async -> UpdateStatusRecord? {
        updateStatus
    }

    public func checkForUpdate(manifestUrl: String?) async -> Bool {
        guard var current = updateStatus else { return false }
        let candidate = UpdateCandidateRecord(
            version: "0.9.1",
            sourceSha: "5a4c2d10",
            minSchemaVersion: 4,
            target: "ios",
            sha256: "9c1f7e2b",
            sizeBytes: 18_400_000,
            changelog: "Fixes tile diff reconnect telemetry.",
            url: manifestUrl ?? "https://updates.akort.dev/ios/0.9.1"
        )
        current = UpdateStatusRecord(
            currentVersion: current.currentVersion,
            currentSourceSha: current.currentSourceSha,
            phase: .available,
            policy: current.policy,
            available: candidate,
            staged: current.staged,
            progress: current.progress,
            lastError: nil,
            lastCheckedAtMs: 1_734_104_000_000,
            activeUpdateId: nil,
            pendingTarget: current.pendingTarget
        )
        updateStatus = current
        return true
    }

    public func stageUpdate(version: String) async -> Bool {
        guard var current = updateStatus, let candidate = current.available, candidate.version == version else { return false }
        current = UpdateStatusRecord(
            currentVersion: current.currentVersion,
            currentSourceSha: current.currentSourceSha,
            phase: .staged,
            policy: current.policy,
            available: candidate,
            staged: candidate,
            progress: UpdateProgressRecord(downloadedBytes: candidate.sizeBytes, totalBytes: candidate.sizeBytes),
            lastError: nil,
            lastCheckedAtMs: current.lastCheckedAtMs,
            activeUpdateId: "upd-\(version)",
            pendingTarget: current.pendingTarget
        )
        updateStatus = current
        return true
    }

    public func applyUpdate(version: String, target: UpdateApplyTarget?, drainMode: UpdateDrainMode?, graceSecs: UInt32?) async -> Bool {
        guard var current = updateStatus, let staged = current.staged, staged.version == version else { return false }
        current = UpdateStatusRecord(
            currentVersion: current.currentVersion,
            currentSourceSha: current.currentSourceSha,
            phase: .applying,
            policy: current.policy,
            available: current.available,
            staged: staged,
            progress: current.progress,
            lastError: nil,
            lastCheckedAtMs: current.lastCheckedAtMs,
            activeUpdateId: current.activeUpdateId,
            pendingTarget: target ?? current.pendingTarget
        )
        _ = drainMode
        _ = graceSecs
        updateStatus = current
        return true
    }

    public func cancelUpdate(version: String?) async -> Bool {
        guard var current = updateStatus else { return false }
        if let version, current.activeUpdateId != "upd-\(version)", current.staged?.version != version, current.available?.version != version {
            return false
        }
        current = UpdateStatusRecord(
            currentVersion: current.currentVersion,
            currentSourceSha: current.currentSourceSha,
            phase: .idle,
            policy: current.policy,
            available: current.available,
            staged: nil,
            progress: nil,
            lastError: nil,
            lastCheckedAtMs: current.lastCheckedAtMs,
            activeUpdateId: nil,
            pendingTarget: nil
        )
        updateStatus = current
        return true
    }

    public func saveUpdatePolicy(_ policy: UpdatePolicyRecord) async -> Bool {
        guard var current = updateStatus else { return false }
        current = UpdateStatusRecord(
            currentVersion: current.currentVersion,
            currentSourceSha: current.currentSourceSha,
            phase: current.phase,
            policy: policy,
            available: current.available,
            staged: current.staged,
            progress: current.progress,
            lastError: current.lastError,
            lastCheckedAtMs: current.lastCheckedAtMs,
            activeUpdateId: current.activeUpdateId,
            pendingTarget: current.pendingTarget
        )
        updateStatus = current
        return true
    }

    public func cancelOutboxEntry(clientRequestId: String) async -> Bool {
        let before = outbox.count
        outbox.removeAll { $0.clientRequestId == clientRequestId }
        return outbox.count != before
    }

    public func editOutboxEntry(clientRequestId: String, newBody: String) async -> PendingOutboxItem? {
        let trimmed = newBody.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, let idx = outbox.firstIndex(where: { $0.clientRequestId == clientRequestId }) else { return nil }
        let current = outbox[idx]
        let updated = PendingOutboxItem(
            clientRequestId: current.clientRequestId,
            threadId: current.threadId,
            body: trimmed,
            createdAtLabel: current.createdAtLabel,
            environmentId: current.environmentId,
            deviceId: current.deviceId
        )
        outbox[idx] = updated
        return updated
    }

    public func flushOutbox() async -> [PendingOutboxItem] {
        let flushed = outbox
        outbox = []
        for item in flushed {
            recordLocalMessage(
                ThreadMessage(
                    id: item.clientRequestId,
                    author: "You",
                    roleBadge: "Queued",
                    body: item.body,
                    timestamp: "Now",
                    isDecision: false,
                    isError: false
                ),
                threadId: item.threadId
            )
        }
        return outbox
    }

    public func listPairedHosts() async -> [PairedHostRecord] {
        pairedHosts
    }

    public func beginPairingQr(qrText: String, address: String) async -> PendingPairingRecord? {
        guard !qrText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
        return makePendingPairing(address: address.isEmpty ? nil : address)
    }

    public func beginPairingTyped(address: String, code: String) async -> PendingPairingRecord? {
        guard !address.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              !code.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return nil }
        return makePendingPairing(address: address)
    }

    private func makePendingPairing(address: String?) -> PendingPairingRecord {
        let pending = PendingPairingRecord(
            pendingId: "pending-\(UUID().uuidString.lowercased())",
            envId: "env-studio",
            address: address,
            deviceId: "ios-local",
            deviceFingerprint: "devfp-ios-local",
            originFingerprint: "origfp-studio",
            spkiFingerprint: "spki-studio",
            grantedScopes: ["read", "act"],
            offerExpiresAtMs: 1_734_104_300_000,
            confirmByMs: 1_734_104_600_000
        )
        pendingPairings[pending.pendingId] = pending
        return pending
    }

    public func confirmPairing(pendingId: String) async -> PairedHostRecord? {
        guard let pending = pendingPairings.removeValue(forKey: pendingId) else { return nil }
        let host = PairedHostRecord(
            envId: pending.envId,
            address: pending.address,
            deviceId: pending.deviceId,
            deviceFingerprint: pending.deviceFingerprint,
            originFingerprint: pending.originFingerprint,
            spkiFingerprint: pending.spkiFingerprint,
            scopes: pending.grantedScopes,
            pairedAtMs: 1_734_104_100_000,
            status: .ready,
            modes: HostModesRecord(
                directEndpoint: pending.address,
                order: [.direct],
                hops: pending.address.map { [RouteHopRecord(kind: .directTls, endpoint: $0)] } ?? []
            ),
            retiredIntentCount: 0
        )
        if let idx = pairedHosts.firstIndex(where: { $0.envId == host.envId }) {
            pairedHosts[idx] = host
        } else {
            pairedHosts.append(host)
        }
        return host
    }

    public func rejectPairing(pendingId: String) async -> Bool {
        pendingPairings.removeValue(forKey: pendingId) != nil || pendingId.hasPrefix("pending-")
    }

    public func forgetHost(envId: String) async -> Bool {
        let before = pairedHosts.count
        pairedHosts.removeAll { $0.envId == envId }
        return pairedHosts.count != before
    }

    public func enableCoordination(envId: String, coordinationUrl: String) async -> HostModesRecord? {
        guard let idx = pairedHosts.firstIndex(where: { $0.envId == envId }) else { return nil }
        let current = pairedHosts[idx]
        var order = current.modes.order
        if !order.contains(.coordination) {
            order.append(.coordination)
        }
        let modes = HostModesRecord(
            directEndpoint: current.modes.directEndpoint,
            coordinationUrl: coordinationUrl,
            publicEndpoint: current.modes.publicEndpoint,
            publicAllowedCidrs: current.modes.publicAllowedCidrs,
            publicAllowsAnyAddress: current.modes.publicAllowsAnyAddress,
            order: order,
            hops: current.modes.hops + [RouteHopRecord(kind: .coord, endpoint: coordinationUrl)]
        )
        pairedHosts[idx] = current.withModes(modes)
        return modes
    }

    public func disableCoordination(envId: String) async -> HostModesRecord? {
        guard let idx = pairedHosts.firstIndex(where: { $0.envId == envId }) else { return nil }
        let current = pairedHosts[idx]
        let modes = HostModesRecord(
            directEndpoint: current.modes.directEndpoint,
            coordinationUrl: nil,
            publicEndpoint: current.modes.publicEndpoint,
            publicAllowedCidrs: current.modes.publicAllowedCidrs,
            publicAllowsAnyAddress: current.modes.publicAllowsAnyAddress,
            order: current.modes.order.filter { $0 != .coordination },
            hops: current.modes.hops.filter { $0.kind != .coord }
        )
        pairedHosts[idx] = current.withModes(modes)
        return modes
    }

    public func enableDirectPublic(envId: String, endpoint: String, allowedCidrs: [String], riskAcknowledged: Bool) async -> HostModesRecord? {
        guard let idx = pairedHosts.firstIndex(where: { $0.envId == envId }),
              !endpoint.isEmpty,
              !allowedCidrs.isEmpty,
              riskAcknowledged else { return nil }
        let current = pairedHosts[idx]
        var order = current.modes.order
        if !order.contains(.directPublic) {
            order.append(.directPublic)
        }
        let allowsAny = allowedCidrs.contains("0.0.0.0/0") || allowedCidrs.contains("::/0")
        let modes = HostModesRecord(
            directEndpoint: current.modes.directEndpoint,
            coordinationUrl: current.modes.coordinationUrl,
            publicEndpoint: endpoint,
            publicAllowedCidrs: allowedCidrs,
            publicAllowsAnyAddress: allowsAny,
            order: order,
            hops: current.modes.hops + [RouteHopRecord(kind: .directTls, endpoint: endpoint)]
        )
        pairedHosts[idx] = current.withModes(modes)
        return modes
    }

    public func disableDirectPublic(envId: String) async -> HostModesRecord? {
        guard let idx = pairedHosts.firstIndex(where: { $0.envId == envId }) else { return nil }
        let current = pairedHosts[idx]
        let modes = HostModesRecord(
            directEndpoint: current.modes.directEndpoint,
            coordinationUrl: current.modes.coordinationUrl,
            publicEndpoint: nil,
            publicAllowedCidrs: [],
            publicAllowsAnyAddress: false,
            order: current.modes.order.filter { $0 != .directPublic },
            hops: current.modes.hops
        )
        pairedHosts[idx] = current.withModes(modes)
        return modes
    }

    public func setRouteOrder(envId: String, order: [RouteMode]) async -> HostModesRecord? {
        guard let idx = pairedHosts.firstIndex(where: { $0.envId == envId }) else { return nil }
        let current = pairedHosts[idx]
        let modes = HostModesRecord(
            directEndpoint: current.modes.directEndpoint,
            coordinationUrl: current.modes.coordinationUrl,
            publicEndpoint: current.modes.publicEndpoint,
            publicAllowedCidrs: current.modes.publicAllowedCidrs,
            publicAllowsAnyAddress: current.modes.publicAllowsAnyAddress,
            order: order,
            hops: current.modes.hops
        )
        pairedHosts[idx] = current.withModes(modes)
        return modes
    }

    public func fetchRetiredIntents(envId: String) async throws -> [PendingOutboxItem] {
        retiredIntentsByEnv[envId] ?? []
    }

    public func discardRetiredIntents(envId: String, clientRequestIds: [String]) async -> UInt64 {
        guard !clientRequestIds.isEmpty else { return 0 }
        let entries = retiredIntentsByEnv[envId] ?? []
        let requested = Set(clientRequestIds)
        let remaining = entries.filter { !requested.contains($0.clientRequestId) }
        let removed = entries.count - remaining.count
        retiredIntentsByEnv[envId] = remaining
        if let idx = pairedHosts.firstIndex(where: { $0.envId == envId }) {
            let current = pairedHosts[idx]
            pairedHosts[idx] = PairedHostRecord(
                envId: current.envId,
                address: current.address,
                deviceId: current.deviceId,
                deviceFingerprint: current.deviceFingerprint,
                originFingerprint: current.originFingerprint,
                spkiFingerprint: current.spkiFingerprint,
                scopes: current.scopes,
                pairedAtMs: current.pairedAtMs,
                status: current.status,
                modes: current.modes,
                retiredIntentCount: UInt64(remaining.count)
            )
        }
        return UInt64(removed)
    }

    private static let knownRequestIds: Set<String> = [
        "req-atlas-refresh",
        "req-beacon-ci-92",
        "req-cedar-grant",
        "req-atlas-scarce-model",
        "req-atlas-browser-origin"
    ]
}

public final class UnavailableAkortMobileClient: AkortMobileClient, @unchecked Sendable {
    public let mode: BackendMode
    public let errorMessage: String

    public init(mode: BackendMode, errorMessage: String) {
        self.mode = mode
        self.errorMessage = errorMessage
    }

    public var lastError: String? { errorMessage }
    public var staleCollections: Set<String> { [] }
    public var hasActiveSession: Bool { false }
    public var isOfflineSession: Bool { true }
    public var sessionEnvironmentId: String { "" }
    public func newRequestId() -> String { UUID().uuidString.lowercased() }

    public func setChangeHandler(_ handler: (@Sendable () -> Void)?) {}
    public func refreshSnapshot() async {}
    public func connectHost(envId: String) async -> Bool { false }
    public func selectHost(envId: String) async -> Bool { false }
    public func openMissionTree(missionId: String) async {}
    public func closeMissionTree(missionId: String) async {}
    public func openThread(threadId: String) async {}
    public func closeThread(threadId: String) async {}
    public func sendMessage(environmentId: String, threadId: String, text: String) async throws -> ReceiptRecord {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func queueDraft(environmentId: String, threadId: String, text: String, clientRequestId: String) async throws {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func deliverDraft(environmentId: String, clientRequestId: String) async throws -> ReceiptRecord {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func steerAgent(agentId: String, turnId: String, method: SteerMethod, text: String?, promoteItemId: String?) async throws -> ReceiptRecord {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func stopAgent(agentId: String, turnId: String) async throws -> ReceiptRecord {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func pauseMission(missionId: String) async throws -> ReceiptRecord {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func resumeMission(missionId: String) async throws -> ReceiptRecord {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func answerRequest(requestId: String, answer: String, optionKey: String?) async throws -> ReceiptRecord {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func revokeDevice(deviceId: String) async throws -> ReceiptRecord {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func suspend() async throws {}
    public func resume() async throws {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func isSuspended() async -> Bool { false }
    public func registerPushToken(platform: PushPlatform, token: String, privacy: PushPrivacy) async throws -> ReceiptRecord {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func unregisterPushToken(platform: PushPlatform?) async throws -> ReceiptRecord {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func parseDeepLink(url: String) throws -> DeepLinkTarget {
        try AkortDeepLinkParser.parse(url: url)
    }
    public func fetchOutbox() async -> [PendingOutboxItem] { [] }
    public func refreshHarnessCapabilities(harnessKey: String) async -> HarnessCapabilityRow? { nil }
    public func fetchMissions() async -> [MissionRow] { [] }
    public func fetchThreadMessages(threadId: String) async -> [ThreadMessage] { [] }
    public func fetchTreeNodes(missionId: String) async -> [TreeNodeRow] { [] }
    public func fetchNeedsYou() async -> [NeedsYouItem] { [] }
    public func fetchMachines() async -> [SovereignMachine] { [] }
    public func fetchCapabilities() async -> [HarnessCapabilityRow] { [] }
    public func fetchAccounts() async -> [AccountRecord] { [] }
    public func fetchFallbackPolicy() async -> FallbackPolicy {
        FallbackPolicy(
            scopeLabel: String(localized: "Role · Coordinator"),
            revision: 0,
            entries: [],
            onMacroQuota: false,
            onProviderOutageAfterSecs: nil,
            onModelError: false,
            onOfflineUseLocal: false,
            failbackPolicy: .newAgentsImmediately
        )
    }
    public func fetchRecoveryBatch() async -> RecoveryBatch? { nil }
    public func listRecoveryLeads(recoveryId: String, pageToken: String?) async -> RecoveryLeadPage {
        RecoveryLeadPage(leads: [], pageInfo: PageInfo(nextPageToken: nil, hasMore: false))
    }
    public func resumeAll(recoveryId: String, leadIds: [String], idempotencyKey: String) async -> ResumeAllResponse {
        ResumeAllResponse(recoveryId: recoveryId, outcomes: [], pageInfo: PageInfo(nextPageToken: nil, hasMore: false), remainingUnresolved: 0)
    }
    public func listRecoveryOutcomes(recoveryId: String, idempotencyKey: String, pageToken: String?) async -> ResumeAllResponse {
        ResumeAllResponse(recoveryId: recoveryId, outcomes: [], pageInfo: PageInfo(nextPageToken: nil, hasMore: false), remainingUnresolved: 0)
    }
    public func listTranscriptPage(threadId: String, pageSize: UInt32, pageToken: String, afterOrdinal: UInt64?, tail: UInt32?, maxTokens: UInt32?, maxItems: UInt32?) async -> TranscriptPageRecord {
        TranscriptPageRecord(items: [])
    }
    public func listMissionsPage(projectId: String?, pageSize: UInt32, pageToken: String) async -> MissionsPageRecord {
        MissionsPageRecord(rows: [])
    }
    public func listRequestsPage(missionId: String?, pageSize: UInt32, pageToken: String) async -> RequestsPageRecord {
        RequestsPageRecord(rows: [])
    }
    public func listDevicesPage(pageSize: UInt32, pageToken: String) async -> DevicesPageRecord {
        DevicesPageRecord(rows: [])
    }
    public func listMarkersPage(threadId: String, pageToken: String?) async -> MarkersPageRecord {
        MarkersPageRecord(rows: [])
    }
    public func setAccountStatus(_ request: SetAccountStatusRequest) async -> AccountRecord? { nil }
    public func setFallbackPolicy(_ policy: FallbackPolicy) async throws -> FallbackPolicy {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func refreshAccountSources() async -> [AccountSourceRecord] { [] }
    public func addAccountSource(_ input: AccountSourceInput) async -> AccountSourceRecord? { nil }
    public func updateAccountSource(_ input: AccountSourceInput) async -> AccountSourceRecord? { nil }
    public func setAccountSourceEnabled(sourceId: String, enabled: Bool) async -> AccountSourceRecord? { nil }
    public func removeAccountSource(sourceId: String) async -> Bool { false }
    public func reorderAccountSources(harnessKey: String, sourceIds: [String]) async -> [AccountSourceRecord] { [] }
    public func fetchModelApprovalPolicies() async -> [ModelApprovalPolicyRecord] { [] }
    public func approveModel(requestId: String, binding: ModelApprovalBindingRecord) async -> Bool { false }
    public func denyModel(requestId: String) async -> Bool { false }
    public func fetchModelApprovalPolicy(roleKey: String, modelKey: String) async -> ModelApprovalPolicyRecord? { nil }
    public func saveModelApprovalPolicy(_ policy: ModelApprovalPolicyRecord) async -> ModelApprovalPolicyRecord? { nil }
    public func answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision) async -> Bool { false }
    public func refreshTabBindings() async -> [BrowserTabBindingRecord] { [] }
    public func fetchArtifact(artifactId: String, expectedSha256: String, maxBytes: UInt64) async throws -> ArtifactBytesResult {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func latestHandoff(threadId: String) -> HandoffNoticeRecord? { nil }
    public func switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy) async -> Bool { false }
    public func restartAgent(agentId: String, contextPolicy: ContextPolicy) async -> Bool { false }
    public func failbackAgent(agentId: String, pinGeneration: UInt64) async -> Bool { false }
    public func handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: UInt64) async -> Bool { false }
    public func fetchDesignGates() async -> [DesignGateRecord] { [] }
    public func fetchDesignArtifacts() async -> [DesignArtifactRecord] { [] }
    public func refreshDesignGate(nodeId: String) async -> DesignGateRecord? { nil }
    public func approveDesign(nodeId: String, reviewedStructuralRevision: UInt64, artifactRevision: UInt64, contentDigest: String) async -> Bool { false }
    public func reviseDesign(nodeId: String, reviewedStructuralRevision: UInt64, artifactRevision: UInt64, feedback: String) async -> Bool { false }
    public func waiveDesignGate(nodeId: String, reviewedStructuralRevision: UInt64, reason: String) async -> Bool { false }
    public func fetchPlanAdoptions() async -> [PlanAdoptionRecord] { [] }
    public func adoptAgent(nodeId: String, agentId: String) async -> Bool { false }
    public func inspectLane(nodeId: String) async -> LaneInspectionRecord? { nil }
    public func refreshThreadReadGrants() async -> [ThreadReadGrantRecord] { [] }
    public func createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind) async -> Bool { false }
    public func revokeThreadReadGrant(grantId: String) async -> Bool { false }
    public func fetchDelegationEfficiency() async -> DelegationEfficiencyRecord? { nil }
    public func fetchMissionRoiSummaries() async -> [MissionRoiSummaryRecord] { [] }
    public func refreshMissionRoi(missionId: String) async -> MissionRoiSummaryRecord? { nil }
    public func refreshDocs(projectId: String, kind: DocKind?) async -> [DocMetaRecord] { [] }
    public func searchDocs(projectId: String, query: String, kind: DocKind?) async -> [DocSectionHitRecord] { [] }
    public func readDoc(projectId: String, docId: String, tocOnly: Bool, section: String?) async -> DocReadResultRecord? { nil }
    public func refreshStaleDocs(projectId: String) async -> [DocMetaRecord] { [] }
    public func docsForFiles(projectId: String, paths: [String]) async -> DocsForFilesResultRecord {
        DocsForFilesResultRecord(rows: [], truncated: false)
    }
    public func markDocVerified(projectId: String, docId: String, commit: String) async -> Bool { false }
    public func upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: UInt64) async -> Bool { false }
    public func rebuildDocsIndex(projectId: String) async -> Bool { false }
    public func refreshUpdateStatus() async -> UpdateStatusRecord? { nil }
    public func checkForUpdate(manifestUrl: String?) async -> Bool { false }
    public func stageUpdate(version: String) async -> Bool { false }
    public func applyUpdate(version: String, target: UpdateApplyTarget?, drainMode: UpdateDrainMode?, graceSecs: UInt32?) async -> Bool { false }
    public func cancelUpdate(version: String?) async -> Bool { false }
    public func saveUpdatePolicy(_ policy: UpdatePolicyRecord) async -> Bool { false }
    public func cancelOutboxEntry(clientRequestId: String) async -> Bool { false }
    public func editOutboxEntry(clientRequestId: String, newBody: String) async -> PendingOutboxItem? { nil }
    public func flushOutbox() async -> [PendingOutboxItem] { [] }
    public func listPairedHosts() async -> [PairedHostRecord] { [] }
    public func beginPairingQr(qrText: String, address: String) async -> PendingPairingRecord? { nil }
    public func beginPairingTyped(address: String, code: String) async -> PendingPairingRecord? { nil }
    public func confirmPairing(pendingId: String) async -> PairedHostRecord? { nil }
    public func rejectPairing(pendingId: String) async -> Bool { false }
    public func forgetHost(envId: String) async -> Bool { false }
    public func enableCoordination(envId: String, coordinationUrl: String) async -> HostModesRecord? { nil }
    public func disableCoordination(envId: String) async -> HostModesRecord? { nil }
    public func enableDirectPublic(envId: String, endpoint: String, allowedCidrs: [String], riskAcknowledged: Bool) async -> HostModesRecord? { nil }
    public func disableDirectPublic(envId: String) async -> HostModesRecord? { nil }
    public func setRouteOrder(envId: String, order: [RouteMode]) async -> HostModesRecord? { nil }
    public func fetchRetiredIntents(envId: String) async throws -> [PendingOutboxItem] {
        throw AkortBridgeError.bridgeFailure(message: errorMessage)
    }
    public func discardRetiredIntents(envId: String, clientRequestIds: [String]) async -> UInt64 { 0 }
}

private final class WeakStoreRef: @unchecked Sendable {
    weak var value: AkortMobileStore?

    init(_ value: AkortMobileStore) {
        self.value = value
    }
}

/// Names one state of one draft; it is made with the text on screen and is spent by the first tap that uses it.
public struct DraftToken: Equatable, Sendable {
    public let environmentId: String
    public let threadId: String
    public let revision: UInt64
}

/// What a composer shows, and the token it hands back with that text.
public struct ComposerDraft: Equatable, Sendable {
    public let token: DraftToken
    public let text: String
}

private struct HostDrafts {
    var texts: [String: String] = [:]
    var revisions: [String: UInt64] = [:]
}

/// One message from the tap until it settles, with the host and the request id it had at the tap.
public struct DraftClaim: Equatable, Sendable {
    public let requestId: String
    public let environmentId: String
    public let threadId: String
    public let text: String
    let wasInComposer: Bool
}

@MainActor
@Observable
public final class AkortMobileStore {
    public private(set) var backendMode: BackendMode
    private let client: any AkortMobileClient
    @ObservationIgnored private var resumeKeysByGroup: [String: String] = [:]
    private static let maxResumeGroupSize = 100
    private static let maxOutcomePages = 64
    @ObservationIgnored private var isApplyingLiveChange = false
    @ObservationIgnored private var hasPendingLiveChange = false

    public var missions: [MissionRow] = []
    public var messagesByThread: [String: [ThreadMessage]] = [:]
    public var treeNodes: [TreeNodeRow] = []
    public var needsYouItems: [NeedsYouItem] = []
    public var machines: [SovereignMachine] = []
    public var capabilities: [HarnessCapabilityRow] = []
    public var accounts: [AccountRecord] = []
    public var fallbackPolicy: FallbackPolicy?

    // Confirmed RecoveryBatch projection ordered monotonically by revision
    public private(set) var recoveryBatch: RecoveryBatch?
    public private(set) var recoveryLeads: [RecoveryLeadEntry] = []
    public private(set) var recoveryOutcomesByLead: [String: RecoveryLeadOutcome] = [:]
    public var isRecoveryBannerDismissed: Bool = false
    public var isResumingRecovery: Bool = false

    // Preserved drafts and offline queue scoped by thread ID
    public private(set) var draftsByThread: [String: String] = [:]
    private var draftRevisions: [String: UInt64] = [:]
    /// The host the composer and its drafts belong to; it changes with the screen, not with the session.
    private var draftsEnvironmentId: String
    @ObservationIgnored private var lastDraftRevision: UInt64 = 0
    @ObservationIgnored private var draftsOfOtherHosts: [String: HostDrafts] = [:]
    /// Ends when every draft tapped so far is stored or has failed to be.
    @ObservationIgnored private var lastHandoff: Task<Void, Never>?
    public var pendingOutbox: [PendingOutboxItem] = []
    public var selectedMissionId: String? = nil
    public var isEnvironmentDisconnected: Bool = false

    public var accountSources: [AccountSourceRecord] = []
    public var modelApprovalPolicies: [ModelApprovalPolicyRecord] = []
    public var tabBindings: [BrowserTabBindingRecord] = []
    public var designGates: [DesignGateRecord] = []
    public var designArtifacts: [DesignArtifactRecord] = []
    public var planAdoptions: [PlanAdoptionRecord] = []
    public var threadReadGrants: [ThreadReadGrantRecord] = []
    public var delegationEfficiency: DelegationEfficiencyRecord?
    public var missionRoiSummaries: [String: MissionRoiSummaryRecord] = [:]
    public var docsIndex: [DocMetaRecord] = []
    public var staleDocs: [DocMetaRecord] = []
    public var updateStatus: UpdateStatusRecord?
    public var pairedHosts: [PairedHostRecord] = []
    public var pairedDevices: [PairedDeviceRecord] = []
    public var pendingPairing: PendingPairingRecord?
    public var staleCollections: Set<String> = []
    public var lastBridgeError: String? = nil
    public var selectedNodeId: String? = nil
    public private(set) var focusedThreadId: String?
    public private(set) var isSessionSuspended: Bool = false
    public private(set) var hasActiveSession: Bool = false
    public private(set) var isUsingShadowBackend: Bool = false
    public private(set) var apnsDeviceToken: String? = nil
    public private(set) var pushPrivacy: PushPrivacy = .generic
    public var pushRegistrationError: String? = nil
    public var activeDeepLinkTarget: DeepLinkTarget? = nil
    public var focusedNeedsYouRequestId: String? = nil
    public var focusedPrId: String? = nil

    public var confirmedRecoveryBannerCount: UInt32 {
        guard !isRecoveryBannerDismissed, let batch = recoveryBatch, batch.unresolvedCount > 0 else {
            return 0
        }
        return batch.unresolvedCount
    }

    private let initialPairedEnvId: String?

    public init(client: any AkortMobileClient = ShadowAkortMobileClient(), initialPairedEnvId: String? = nil) {
        self.client = client
        self.draftsEnvironmentId = client.sessionEnvironmentId
        self.initialPairedEnvId = initialPairedEnvId
        self.backendMode = client.mode
        self.isUsingShadowBackend = client is ShadowAkortMobileClient
        self.hasActiveSession = client.hasActiveSession
        self.selectedMissionId = self.isUsingShadowBackend ? "mission-atlas" : nil
        self.lastBridgeError = client.lastError
        if !self.isUsingShadowBackend {
            self.isEnvironmentDisconnected = !client.hasActiveSession || client.isOfflineSession
        }
        let ref = WeakStoreRef(self)
        client.setChangeHandler {
            Task { @MainActor in
                await ref.value?.handleLiveChange()
            }
        }
    }

    public static func makePaired(
        storageDir: String?,
        deviceId: String,
        principalId: String,
        deviceLabel: String,
        initialEnvId: String? = nil
    ) -> AkortMobileStore {
        #if canImport(AkortMobileFFI)
        do {
            let client = try FfiAkortMobileClient.connectPaired(
                storageDir: storageDir,
                deviceId: deviceId,
                principalId: principalId,
                deviceLabel: deviceLabel,
                initialEnvId: initialEnvId
            )
            return AkortMobileStore(client: client, initialPairedEnvId: initialEnvId)
        } catch {
            let message = String.localizedStringWithFormat(
                String(localized: "error.host_store_unavailable"),
                error.localizedDescription
            )
            return AkortMobileStore(client: UnavailableAkortMobileClient(mode: .paired, errorMessage: message))
        }
        #else
        return AkortMobileStore(
            client: UnavailableAkortMobileClient(
                mode: .paired,
                errorMessage: String(localized: "error.ffi_unavailable")
            )
        )
        #endif
    }

    public static func make(
        mode: BackendMode,
        environmentId: String = "env-studio",
        principalId: String = "principal-ios",
        deviceId: String = "ios-local",
        storageDir: String? = nil
    ) -> AkortMobileStore {
        if mode == .shadow {
            return AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        }
        #if canImport(AkortMobileFFI)
        do {
            let client = try FfiAkortMobileClient.connect(
                mode: mode,
                environmentId: environmentId,
                principalId: principalId,
                deviceId: deviceId,
                storageDir: storageDir
            )
            return AkortMobileStore(client: client)
        } catch {
            let message = String.localizedStringWithFormat(
                String(localized: "error.session_connect_failed"),
                error.localizedDescription
            )
            return AkortMobileStore(client: UnavailableAkortMobileClient(mode: mode, errorMessage: message))
        }
        #else
        return AkortMobileStore(
            client: UnavailableAkortMobileClient(
                mode: mode,
                errorMessage: String(localized: "error.ffi_unavailable")
            )
        )
        #endif
    }

    public func bootstrap() async {
        if client.mode == .paired && !client.hasActiveSession {
            pairedHosts = await client.listPairedHosts()
            let preferred = initialPairedEnvId.flatMap { id in
                pairedHosts.first(where: { $0.envId == id })?.envId
            }
            if let targetEnv = preferred ?? pairedHosts.first(where: { $0.status == .ready })?.envId {
                if await client.connectHost(envId: targetEnv) {
                    adoptHostSwitch(to: targetEnv)
                }
            }
        }
        await client.refreshSnapshot()
        if draftsEnvironmentId.isEmpty {
            draftsEnvironmentId = client.sessionEnvironmentId
        }
        async let m = client.fetchMissions()
        async let n = client.fetchNeedsYou()
        async let env = client.fetchMachines()
        async let cap = client.fetchCapabilities()
        async let acc = client.fetchAccounts()
        async let pol = client.fetchFallbackPolicy()
        async let rec = client.fetchRecoveryBatch()
        async let srcs = client.refreshAccountSources()
        async let approvalPolicies = client.fetchModelApprovalPolicies()
        async let tabs = client.refreshTabBindings()
        async let gates = client.fetchDesignGates()
        async let artifacts = client.fetchDesignArtifacts()
        async let adoptions = client.fetchPlanAdoptions()
        async let grants = client.refreshThreadReadGrants()
        async let efficiency = client.fetchDelegationEfficiency()
        async let roi = client.fetchMissionRoiSummaries()
        async let upd = client.refreshUpdateStatus()
        async let queued = client.fetchOutbox()

        missions = await m
        needsYouItems = await n
        machines = await env
        capabilities = await cap
        accounts = await acc
        let fetchedPolicy = await pol
        fallbackPolicy = mergeFallbackPolicy(current: fallbackPolicy, incoming: fetchedPolicy)
        accountSources = await srcs
        modelApprovalPolicies = await approvalPolicies
        tabBindings = await tabs
        designGates = await gates
        designArtifacts = await artifacts
        planAdoptions = await adoptions
        threadReadGrants = await grants
        delegationEfficiency = await efficiency
        var roiMap: [String: MissionRoiSummaryRecord] = [:]
        for summary in await roi {
            roiMap[summary.missionId] = summary
        }
        missionRoiSummaries = roiMap
        updateStatus = await upd
        pendingOutbox = await queued
        pairedHosts = await client.listPairedHosts()
        if client.hasActiveSession {
            pairedDevices = (await client.listDevicesPage(pageSize: 100, pageToken: "")).rows
            if let token = apnsDeviceToken {
                _ = await registerPushToken(token: token, privacy: pushPrivacy)
            }
        }
        if let batch = await rec {
            applyConfirmedRecoveryBatch(batch)
            recoveryLeads = await loadAllRecoveryLeads(recoveryId: batch.recoveryId)
        }
        let knownSelection = selectedMissionId.flatMap { id in missions.contains(where: { $0.id == id }) ? id : nil }
        let missionId = knownSelection ?? missions.first?.id
        if let missionId {
            await selectMission(missionId)
        }
        if let rootThread = missions.first?.rootThreadId {
            await openThread(threadId: rootThread)
        }
        syncDiagnostics()
    }

    public func retryConnection() async {
        pairedHosts = await client.listPairedHosts()
        if !client.hasActiveSession,
           let targetEnv = pairedHosts.first(where: { $0.status == .ready })?.envId ?? pairedHosts.first?.envId {
            if await client.connectHost(envId: targetEnv) {
                adoptHostSwitch(to: targetEnv)
            }
        }
        await bootstrap()
    }

    public func selectMission(_ missionId: String) async {
        if let previous = selectedMissionId, previous != missionId {
            await client.closeMissionTree(missionId: previous)
        }
        selectedMissionId = missionId
        await client.openMissionTree(missionId: missionId)
        treeNodes = await client.fetchTreeNodes(missionId: missionId)
        syncDiagnostics()
    }

    public func openThread(threadId: String) async {
        if let previous = focusedThreadId, previous != threadId {
            await client.closeThread(threadId: previous)
        }
        focusedThreadId = threadId
        await client.openThread(threadId: threadId)
        messagesByThread[threadId] = await client.fetchThreadMessages(threadId: threadId)
        syncDiagnostics()
    }

    public func closeThread(threadId: String) async {
        guard focusedThreadId == threadId else { return }
        focusedThreadId = nil
        await client.closeThread(threadId: threadId)
    }

    public func connectHost(envId: String) async {
        if await client.connectHost(envId: envId) {
            adoptHostSwitch(to: envId)
            await bootstrap()
        }
        syncDiagnostics()
    }

    public func selectHost(envId: String) async {
        if await client.selectHost(envId: envId) {
            adoptHostSwitch(to: envId)
            await bootstrap()
        }
        syncDiagnostics()
    }

    public func refreshHarnessCapabilities(harnessKey: String) async {
        if let row = await client.refreshHarnessCapabilities(harnessKey: harnessKey) {
            if let idx = capabilities.firstIndex(where: { $0.id == row.id }) {
                capabilities[idx] = row
            } else {
                capabilities.append(row)
            }
        }
        syncDiagnostics()
    }

    private func adoptHostSwitch(to envId: String) {
        if envId != draftsEnvironmentId {
            // Drafts written before any host was known go to the first host that is shown.
            if !draftsEnvironmentId.isEmpty {
                draftsOfOtherHosts[draftsEnvironmentId] = HostDrafts(texts: draftsByThread, revisions: draftRevisions)
                let drafts = draftsOfOtherHosts.removeValue(forKey: envId) ?? HostDrafts()
                draftsByThread = drafts.texts
                draftRevisions = drafts.revisions
            }
            draftsEnvironmentId = envId
        }
        backendMode = client.mode
        messagesByThread = [:]
        treeNodes = []
        focusedThreadId = nil
        recoveryBatch = nil
        recoveryLeads = []
        recoveryOutcomesByLead = [:]
        resumeKeysByGroup = [:]
        fallbackPolicy = nil
    }

    private func mergeFallbackPolicy(current: FallbackPolicy?, incoming: FallbackPolicy?) -> FallbackPolicy? {
        guard let incoming else { return current }
        if let current, current.id == incoming.id, incoming.revision < current.revision {
            return current
        }
        return incoming
    }

    private func handleLiveChange() async {
        guard !isApplyingLiveChange else {
            hasPendingLiveChange = true
            return
        }
        isApplyingLiveChange = true
        defer { isApplyingLiveChange = false }
        repeat {
            hasPendingLiveChange = false
            await applyLiveSnapshot()
        } while hasPendingLiveChange
    }

    private func applyLiveSnapshot() async {
        missions = await client.fetchMissions()
        needsYouItems = await client.fetchNeedsYou()
        accounts = await client.fetchAccounts()
        capabilities = await client.fetchCapabilities()
        let livePolicy = await client.fetchFallbackPolicy()
        fallbackPolicy = mergeFallbackPolicy(current: fallbackPolicy, incoming: livePolicy)
        pendingOutbox = await client.fetchOutbox()
        if let batch = await client.fetchRecoveryBatch() {
            applyConfirmedRecoveryBatch(batch)
        }
        if let missionId = selectedMissionId {
            treeNodes = await client.fetchTreeNodes(missionId: missionId)
        }
        if let threadId = focusedThreadId {
            messagesByThread[threadId] = await client.fetchThreadMessages(threadId: threadId)
        }
        syncDiagnostics()
    }

    private func loadAllRecoveryLeads(recoveryId: String) async -> [RecoveryLeadEntry] {
        var leads: [RecoveryLeadEntry] = []
        var token: String? = nil
        var seenTokens: Set<String> = []
        while true {
            let page = await client.listRecoveryLeads(recoveryId: recoveryId, pageToken: token)
            leads.append(contentsOf: page.leads)
            guard page.pageInfo.hasMore,
                  let next = page.pageInfo.nextPageToken,
                  seenTokens.insert(next).inserted else { break }
            token = next
        }
        return leads
    }

    static func makeIdempotencyKey() -> String {
        let ms = UInt64(max(0, Date().timeIntervalSince1970 * 1000))
        var bytes = (0..<16).map { _ in UInt8.random(in: 0...255) }
        for i in 0..<6 {
            bytes[i] = UInt8((ms >> UInt64(8 * (5 - i))) & 0xff)
        }
        bytes[6] = (bytes[6] & 0x0f) | 0x70
        bytes[8] = (bytes[8] & 0x3f) | 0x80
        let uuid = UUID(uuid: (
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
        ))
        return uuid.uuidString.lowercased()
    }

    public func applyConfirmedRecoveryBatch(_ incoming: RecoveryBatch) {
        if let current = recoveryBatch,
           current.recoveryId == incoming.recoveryId,
           incoming.revision < current.revision {
            return
        }
        recoveryBatch = incoming
        if incoming.unresolvedCount == 0 {
            isRecoveryBannerDismissed = false
        }
    }

    public func mergeRecoveryAttemptResponse(_ response: ResumeAllResponse) {
        // Never set the banner count from remainingUnresolved; keep per-lead outcomes only
        for outcome in response.outcomes {
            recoveryOutcomesByLead[outcome.leadId] = outcome
        }
    }

    public func resumeAllUnresolvedLeads() async {
        guard !isResumingRecovery, let batch = recoveryBatch, batch.unresolvedCount > 0 else { return }
        isResumingRecovery = true
        defer { isResumingRecovery = false }

        let leads = await loadAllRecoveryLeads(recoveryId: batch.recoveryId)
        recoveryLeads = leads
        let eligibleIds = leads
            .filter { $0.unresolved && $0.eligible }
            .map(\.leadId)
            .sorted()
        guard !eligibleIds.isEmpty else { return }

        let groups = stride(from: 0, to: eligibleIds.count, by: Self.maxResumeGroupSize).map {
            Array(eligibleIds[$0..<min($0 + Self.maxResumeGroupSize, eligibleIds.count)])
        }
        for group in groups {
            let groupKey = "\(batch.recoveryId):\(group.joined(separator: ","))"
            let idempotencyKey = resumeKeysByGroup[groupKey] ?? Self.makeIdempotencyKey()
            resumeKeysByGroup[groupKey] = idempotencyKey
            let response = await client.resumeAll(
                recoveryId: batch.recoveryId,
                leadIds: group,
                idempotencyKey: idempotencyKey
            )
            let confirmed = !(response.outcomes.isEmpty && client.lastError != nil)
            mergeRecoveryAttemptResponse(response)
            var page = response
            var drainedPages = 0
            while page.pageInfo.hasMore,
                  let nextToken = page.pageInfo.nextPageToken,
                  !nextToken.isEmpty,
                  drainedPages < Self.maxOutcomePages {
                page = await client.listRecoveryOutcomes(
                    recoveryId: batch.recoveryId,
                    idempotencyKey: idempotencyKey,
                    pageToken: nextToken
                )
                mergeRecoveryAttemptResponse(page)
                drainedPages += 1
            }
            if confirmed {
                resumeKeysByGroup[groupKey] = nil
            }
        }

        if let refreshed = await client.fetchRecoveryBatch() {
            applyConfirmedRecoveryBatch(refreshed)
        }
        recoveryLeads = await loadAllRecoveryLeads(recoveryId: batch.recoveryId)
        syncDiagnostics()
    }

    public func dismissRecoveryBanner() {
        isRecoveryBannerDismissed = true
    }

    public func composerDraft(threadId: String) -> ComposerDraft {
        ComposerDraft(
            token: DraftToken(
                environmentId: draftsEnvironmentId,
                threadId: threadId,
                revision: draftRevisions[threadId] ?? 0
            ),
            text: draftsByThread[threadId] ?? ""
        )
    }

    /// Keeps what the user typed with the host of the composer it was typed in, even when another one is on screen by now.
    public func updateDraft(_ token: DraftToken, text: String) {
        changeDraft(environmentId: token.environmentId, threadId: token.threadId) { _ in text }
    }

    /// Empties the draft the token was made for; one that was edited or taken since stays.
    public func discardDraft(_ token: DraftToken) {
        guard isCurrent(token) else { return }
        updateDraft(token, text: "")
    }

    private func isCurrent(_ token: DraftToken) -> Bool {
        token == composerDraft(threadId: token.threadId).token
    }

    /// Changes a draft and spends every token made for its earlier text.
    private func changeDraft(environmentId: String, threadId: String, _ change: (String) -> String) {
        lastDraftRevision += 1
        if environmentId.isEmpty || environmentId == draftsEnvironmentId {
            draftsByThread[threadId] = change(draftsByThread[threadId] ?? "")
            draftRevisions[threadId] = lastDraftRevision
        } else {
            var drafts = draftsOfOtherHosts[environmentId] ?? HostDrafts()
            drafts.texts[threadId] = change(drafts.texts[threadId] ?? "")
            drafts.revisions[threadId] = lastDraftRevision
            draftsOfOtherHosts[environmentId] = drafts
        }
    }

    /// Spends the token and takes the text out of the composer at the tap; nil when the token is stale, and then the draft stays where it is.
    public func claimDraft(_ token: DraftToken, text: String) -> DraftClaim? {
        let trimmed = text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return nil }
        guard token.environmentId == draftsEnvironmentId else {
            lastBridgeError = String(localized: "error.draft_of_another_host")
            return nil
        }
        // The first tap on this text, or an edit, has spent the token already.
        guard isCurrent(token) else { return nil }
        let wasInComposer = draftsByThread[token.threadId]?.trimmingCharacters(in: .whitespacesAndNewlines) == trimmed
        changeDraft(environmentId: token.environmentId, threadId: token.threadId) { wasInComposer ? "" : $0 }
        return DraftClaim(
            requestId: client.newRequestId(),
            environmentId: token.environmentId,
            threadId: token.threadId,
            text: trimmed,
            wasInComposer: wasInComposer
        )
    }

    /// Gives the text back to the composer of the host it was written for, before anything written since.
    private func restoreDraft(_ claim: DraftClaim) {
        guard claim.wasInComposer else { return }
        changeDraft(environmentId: claim.environmentId, threadId: claim.threadId) { current in
            current.isEmpty ? claim.text : claim.text + "\n" + current
        }
    }

    @discardableResult
    public func queueMessageAsync(threadId: String, text: String) async -> Bool {
        guard let claim = claimDraft(composerDraft(threadId: threadId).token, text: text) else { return false }
        return await queueDraft(claim)
    }

    @discardableResult
    public func queueDraft(_ claim: DraftClaim) async -> Bool {
        await startQueueing(claim).value
    }

    /// Call it at the tap: it takes its place behind the earlier drafts before it returns; the task is true once the draft is stored, even if the host refuses it.
    @discardableResult
    public func startQueueing(_ claim: DraftClaim) -> Task<Bool, Never> {
        let previous = lastHandoff
        let isOffline = isEnvironmentDisconnected
        let handoff = Task { [client] () -> (any Error)? in
            await previous?.value
            if let shadow = client as? ShadowAkortMobileClient {
                await shadow.setOffline(isOffline)
            }
            do {
                try await client.queueDraft(
                    environmentId: claim.environmentId,
                    threadId: claim.threadId,
                    text: claim.text,
                    clientRequestId: claim.requestId
                )
                return nil
            } catch {
                return error
            }
        }
        lastHandoff = Task { _ = await handoff.value }
        return Task {
            if let error = await handoff.value {
                restoreDraft(claim)
                syncDiagnostics()
                lastBridgeError = error.localizedDescription
                return false
            }
            await deliver(claim)
            return true
        }
    }

    /// Sends a stored draft; no failure here gives the text back, because the outbox holds it.
    private func deliver(_ claim: DraftClaim) async {
        var failure: String?
        do {
            let receipt = try await client.deliverDraft(environmentId: claim.environmentId, clientRequestId: claim.requestId)
            if !receipt.phase.isSuccess {
                failure = receipt.failureMessage
            }
        } catch {
            failure = error.localizedDescription
        }
        pendingOutbox = await client.fetchOutbox()
        await reloadMessages(after: claim)
        syncDiagnostics()
        if let failure {
            lastBridgeError = failure
        }
    }

    private func reloadMessages(after claim: DraftClaim) async {
        guard claim.environmentId == draftsEnvironmentId else { return }
        let messages = await client.fetchThreadMessages(threadId: claim.threadId)
        guard claim.environmentId == draftsEnvironmentId else { return }
        messagesByThread[claim.threadId] = messages
    }

    public func submitNeedsYouAnswer(requestId: String, answer: String, optionKey: String? = nil) {
        let trimmed = answer.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        guard !isEnvironmentDisconnected else {
            lastBridgeError = Self.offlineAnswerMessage
            return
        }
        guard let shadow = client as? ShadowAkortMobileClient else {
            Task { await submitNeedsYouAnswerAsync(requestId: requestId, answer: answer, optionKey: optionKey) }
            return
        }
        guard let item = needsYouItems.first(where: { $0.requestId == requestId && $0.desktopOutcome == nil }) else { return }
        if case let .rejected(message) = Self.resolveNeedsYouOptionKey(item: item, answer: trimmed, optionKey: optionKey) {
            lastBridgeError = message
            return
        }
        needsYouItems.removeAll { $0.requestId == requestId && $0.desktopOutcome == nil }
        Task { await shadow.recordLocalAnswer(requestId: requestId) }
    }

    public func submitNeedsYouAnswerAsync(requestId: String, answer: String, optionKey: String? = nil) async {
        let trimmed = answer.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        guard !isEnvironmentDisconnected else {
            lastBridgeError = Self.offlineAnswerMessage
            return
        }
        let item = needsYouItems.first(where: { $0.requestId == requestId })
        let resolvedOptionKey: String?
        switch Self.resolveNeedsYouOptionKey(item: item, answer: trimmed, optionKey: optionKey) {
        case let .resolved(key):
            resolvedOptionKey = key
        case let .rejected(message):
            lastBridgeError = message
            return
        }
        do {
            let receipt = try await client.answerRequest(requestId: requestId, answer: trimmed, optionKey: resolvedOptionKey)
            guard receipt.phase.isSuccess else {
                syncDiagnostics()
                lastBridgeError = receipt.failureMessage
                return
            }
            needsYouItems = await client.fetchNeedsYou()
            syncDiagnostics()
        } catch {
            syncDiagnostics()
            lastBridgeError = error.localizedDescription
        }
    }

    private enum NeedsYouOptionResolution {
        case resolved(String?)
        case rejected(String)
    }

    private static func resolveNeedsYouOptionKey(
        item: NeedsYouItem?,
        answer: String,
        optionKey: String?
    ) -> NeedsYouOptionResolution {
        if let explicitKey = optionKey?.trimmingCharacters(in: .whitespacesAndNewlines), !explicitKey.isEmpty {
            guard let matchedId = item?.options.first(where: { $0.id == explicitKey })?.id else {
                return .rejected(String(localized: "Selected option is no longer available."))
            }
            return .resolved(matchedId)
        }
        let matchedId = item?.options.first(where: { $0.id == answer || $0.label == answer })?.id
        if item?.kind == .actionPrompt && matchedId == nil {
            return .rejected(String(localized: "Action prompts require selecting one of the listed options."))
        }
        return .resolved(matchedId)
    }

    private static var offlineAnswerMessage: String {
        String(localized: "This host is offline. Answer again once it reconnects.")
    }

    public func updateAccountStatus(
        harnessId: String,
        accountId: String,
        status: AccountLifecycleStatus,
        drainPolicy: AccountDrainPolicy
    ) async {
        let request = SetAccountStatusRequest(
            harnessId: harnessId,
            accountId: accountId,
            status: status,
            drainPolicy: drainPolicy,
            idempotencyKey: UUID().uuidString.lowercased()
        )
        if let updated = await client.setAccountStatus(request),
           let idx = accounts.firstIndex(where: { $0.id == updated.id }) {
            accounts[idx] = updated
        }
    }

    public func saveFallbackPolicy(_ policy: FallbackPolicy) async {
        do {
            fallbackPolicy = try await client.setFallbackPolicy(policy)
            syncDiagnostics()
        } catch {
            syncDiagnostics()
            lastBridgeError = error.localizedDescription
        }
    }

    private func syncDiagnostics() {
        backendMode = client.mode
        hasActiveSession = client.hasActiveSession
        if !isUsingShadowBackend {
            isEnvironmentDisconnected = !client.hasActiveSession || client.isOfflineSession
        }
        staleCollections = client.staleCollections
        lastBridgeError = client.lastError
    }

    @discardableResult
    public func sendMessage(threadId: String, text: String) async -> Bool {
        guard let claim = claimDraft(composerDraft(threadId: threadId).token, text: text) else { return false }
        return await sendDraft(claim)
    }

    @discardableResult
    public func sendDraft(_ claim: DraftClaim) async -> Bool {
        if isEnvironmentDisconnected {
            return await queueDraft(claim)
        }
        if let shadow = client as? ShadowAkortMobileClient {
            await shadow.setOffline(isEnvironmentDisconnected)
        }
        do {
            let receipt = try await client.sendMessage(
                environmentId: claim.environmentId,
                threadId: claim.threadId,
                text: claim.text
            )
            guard receipt.phase.isSuccess else {
                restoreDraft(claim)
                syncDiagnostics()
                lastBridgeError = receipt.failureMessage
                return false
            }
            await reloadMessages(after: claim)
            syncDiagnostics()
            return true
        } catch {
            restoreDraft(claim)
            syncDiagnostics()
            lastBridgeError = error.localizedDescription
            return false
        }
    }

    @discardableResult
    public func steerAgent(
        agentId: String,
        turnId: String,
        method: SteerMethod = .sendNow,
        text: String?,
        promoteItemId: String? = nil,
        threadId: String? = nil
    ) async -> Bool {
        guard !isEnvironmentDisconnected else {
            lastBridgeError = String(localized: "error.action_requires_online")
            return false
        }
        let trimmedText = text?.trimmingCharacters(in: .whitespacesAndNewlines)
        let payloadText = (trimmedText?.isEmpty == false) ? trimmedText : nil
        guard payloadText != nil || promoteItemId != nil else { return false }
        let targetThreadId = threadId ?? focusedThreadId
        let environmentId = draftsEnvironmentId
        do {
            let receipt = try await client.steerAgent(
                agentId: agentId,
                turnId: turnId,
                method: method,
                text: payloadText,
                promoteItemId: promoteItemId
            )
            guard receipt.phase.isSuccess else {
                syncDiagnostics()
                lastBridgeError = receipt.failureMessage
                return false
            }
            if let targetThreadId, let payloadText {
                changeDraft(environmentId: environmentId, threadId: targetThreadId) { current in
                    current.trimmingCharacters(in: .whitespacesAndNewlines) == payloadText ? "" : current
                }
            }
            if let targetThreadId {
                messagesByThread[targetThreadId] = await client.fetchThreadMessages(threadId: targetThreadId)
            }
            if let missionId = selectedMissionId {
                treeNodes = await client.fetchTreeNodes(missionId: missionId)
            }
            syncDiagnostics()
            return true
        } catch {
            syncDiagnostics()
            lastBridgeError = error.localizedDescription
            return false
        }
    }

    @discardableResult
    public func stopAgent(agentId: String, turnId: String) async -> Bool {
        guard !isEnvironmentDisconnected else {
            lastBridgeError = String(localized: "error.action_requires_online")
            return false
        }
        do {
            let receipt = try await client.stopAgent(agentId: agentId, turnId: turnId)
            guard receipt.phase.isSuccess else {
                syncDiagnostics()
                lastBridgeError = receipt.failureMessage
                return false
            }
            missions = await client.fetchMissions()
            if let missionId = selectedMissionId {
                treeNodes = await client.fetchTreeNodes(missionId: missionId)
            }
            if let threadId = focusedThreadId {
                messagesByThread[threadId] = await client.fetchThreadMessages(threadId: threadId)
            }
            syncDiagnostics()
            return true
        } catch {
            syncDiagnostics()
            lastBridgeError = error.localizedDescription
            return false
        }
    }

    @discardableResult
    public func pauseMission(missionId: String) async -> Bool {
        guard !isEnvironmentDisconnected else {
            lastBridgeError = String(localized: "error.action_requires_online")
            return false
        }
        do {
            let receipt = try await client.pauseMission(missionId: missionId)
            guard receipt.phase.isSuccess else {
                syncDiagnostics()
                lastBridgeError = receipt.failureMessage
                return false
            }
            missions = await client.fetchMissions()
            if selectedMissionId == missionId {
                treeNodes = await client.fetchTreeNodes(missionId: missionId)
            }
            syncDiagnostics()
            return true
        } catch {
            syncDiagnostics()
            lastBridgeError = error.localizedDescription
            return false
        }
    }

    @discardableResult
    public func resumeMission(missionId: String) async -> Bool {
        guard !isEnvironmentDisconnected else {
            lastBridgeError = String(localized: "error.action_requires_online")
            return false
        }
        do {
            let receipt = try await client.resumeMission(missionId: missionId)
            guard receipt.phase.isSuccess else {
                syncDiagnostics()
                lastBridgeError = receipt.failureMessage
                return false
            }
            missions = await client.fetchMissions()
            if selectedMissionId == missionId {
                treeNodes = await client.fetchTreeNodes(missionId: missionId)
            }
            syncDiagnostics()
            return true
        } catch {
            syncDiagnostics()
            lastBridgeError = error.localizedDescription
            return false
        }
    }

    @discardableResult
    public func revokeDevice(deviceId: String) async -> Bool {
        do {
            let receipt = try await client.revokeDevice(deviceId: deviceId)
            guard receipt.phase.isSuccess else {
                syncDiagnostics()
                lastBridgeError = receipt.failureMessage
                return false
            }
            await refreshPairedDevices()
            syncDiagnostics()
            return true
        } catch {
            syncDiagnostics()
            lastBridgeError = error.localizedDescription
            return false
        }
    }

    public func suspend() async {
        guard client.hasActiveSession else { return }
        do {
            try await client.suspend()
            isSessionSuspended = await client.isSuspended()
        } catch {
            lastBridgeError = error.localizedDescription
        }
    }

    public func resume() async {
        guard client.hasActiveSession else { return }
        do {
            try await client.resume()
            isSessionSuspended = await client.isSuspended()
            syncDiagnostics()
        } catch {
            lastBridgeError = error.localizedDescription
        }
    }

    public func isSuspended() async -> Bool {
        let suspended = await client.isSuspended()
        isSessionSuspended = suspended
        return suspended
    }

    @discardableResult
    public func registerPushToken(token: String, privacy: PushPrivacy = .generic) async -> Bool {
        let trimmed = token.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return false }
        apnsDeviceToken = trimmed
        pushPrivacy = privacy
        pushRegistrationError = nil
        guard client.hasActiveSession else { return false }
        do {
            let receipt = try await client.registerPushToken(platform: .ios, token: trimmed, privacy: privacy)
            guard receipt.phase.isSuccess else {
                pushRegistrationError = receipt.failureMessage
                return false
            }
            return true
        } catch {
            pushRegistrationError = error.localizedDescription
            return false
        }
    }

    @discardableResult
    public func unregisterPushToken(platform: PushPlatform? = .ios) async -> Bool {
        guard client.hasActiveSession else {
            apnsDeviceToken = nil
            return true
        }
        do {
            let receipt = try await client.unregisterPushToken(platform: platform)
            guard receipt.phase.isSuccess else {
                pushRegistrationError = receipt.failureMessage
                return false
            }
            apnsDeviceToken = nil
            return true
        } catch {
            pushRegistrationError = error.localizedDescription
            return false
        }
    }

    public func parseDeepLink(url: String) throws -> DeepLinkTarget {
        try client.parseDeepLink(url: url)
    }

    public static func parseDeepLink(url: String) throws -> DeepLinkTarget {
        try AkortDeepLinkParser.parse(url: url)
    }

    public func refreshPairedDevices() async {
        let page = await client.listDevicesPage(pageSize: 100, pageToken: "")
        pairedDevices = page.rows
        syncDiagnostics()
    }

    public func listTranscriptPage(
        threadId: String,
        pageSize: UInt32 = 50,
        pageToken: String = "",
        afterOrdinal: UInt64? = nil,
        tail: UInt32? = nil,
        maxTokens: UInt32? = nil,
        maxItems: UInt32? = nil
    ) async -> TranscriptPageRecord {
        let page = await client.listTranscriptPage(
            threadId: threadId,
            pageSize: pageSize,
            pageToken: pageToken,
            afterOrdinal: afterOrdinal,
            tail: tail,
            maxTokens: maxTokens,
            maxItems: maxItems
        )
        syncDiagnostics()
        return page
    }

    public func listMissionsPage(
        projectId: String? = nil,
        pageSize: UInt32 = 50,
        pageToken: String = ""
    ) async -> MissionsPageRecord {
        let page = await client.listMissionsPage(projectId: projectId, pageSize: pageSize, pageToken: pageToken)
        syncDiagnostics()
        return page
    }

    public func listRequestsPage(
        missionId: String? = nil,
        pageSize: UInt32 = 50,
        pageToken: String = ""
    ) async -> RequestsPageRecord {
        let page = await client.listRequestsPage(missionId: missionId, pageSize: pageSize, pageToken: pageToken)
        syncDiagnostics()
        return page
    }

    public func listDevicesPage(pageSize: UInt32 = 50, pageToken: String = "") async -> DevicesPageRecord {
        let page = await client.listDevicesPage(pageSize: pageSize, pageToken: pageToken)
        syncDiagnostics()
        return page
    }

    public func listMarkersPage(threadId: String, pageToken: String? = nil) async -> MarkersPageRecord {
        let page = await client.listMarkersPage(threadId: threadId, pageToken: pageToken)
        syncDiagnostics()
        return page
    }

    public func refreshAccountSources() async {
        accountSources = await client.refreshAccountSources()
        syncDiagnostics()
    }

    public func addAccountSource(_ input: AccountSourceInput) async {
        if let added = await client.addAccountSource(input) {
            accountSources.removeAll { $0.id == added.id }
            accountSources.append(added)
            accountSources.sort { $0.priority < $1.priority }
        }
        syncDiagnostics()
    }

    public func updateAccountSource(_ input: AccountSourceInput) async {
        if let updated = await client.updateAccountSource(input),
           let idx = accountSources.firstIndex(where: { $0.id == updated.id }) {
            accountSources[idx] = updated
        }
        syncDiagnostics()
    }

    public func setAccountSourceEnabled(sourceId: String, enabled: Bool) async {
        if let updated = await client.setAccountSourceEnabled(sourceId: sourceId, enabled: enabled),
           let idx = accountSources.firstIndex(where: { $0.id == updated.id }) {
            accountSources[idx] = updated
        }
        syncDiagnostics()
    }

    public func removeAccountSource(sourceId: String) async {
        if await client.removeAccountSource(sourceId: sourceId) {
            accountSources.removeAll { $0.id == sourceId }
            let refreshed = await client.refreshAccountSources()
            if client.lastError == nil {
                accountSources = refreshed
            }
        }
        syncDiagnostics()
    }

    public func reorderAccountSources(harnessKey: String, sourceIds: [String]) async {
        accountSources = await client.reorderAccountSources(harnessKey: harnessKey, sourceIds: sourceIds)
        syncDiagnostics()
    }

    public func approveModel(requestId: String, binding: ModelApprovalBindingRecord) async {
        if await client.approveModel(requestId: requestId, binding: binding) {
            needsYouItems.removeAll { $0.requestId == requestId && $0.desktopOutcome == nil }
        }
        syncDiagnostics()
    }

    public func denyModel(requestId: String) async {
        if await client.denyModel(requestId: requestId) {
            needsYouItems.removeAll { $0.requestId == requestId && $0.desktopOutcome == nil }
        }
        syncDiagnostics()
    }

    public func fetchModelApprovalPolicy(roleKey: String, modelKey: String) async -> ModelApprovalPolicyRecord? {
        let policy = await client.fetchModelApprovalPolicy(roleKey: roleKey, modelKey: modelKey)
        syncDiagnostics()
        return policy
    }

    public func saveModelApprovalPolicy(_ policy: ModelApprovalPolicyRecord) async {
        if let saved = await client.saveModelApprovalPolicy(policy) {
            if let idx = modelApprovalPolicies.firstIndex(where: { $0.roleKey == saved.roleKey && $0.modelKey == saved.modelKey }) {
                modelApprovalPolicies[idx] = saved
            } else {
                modelApprovalPolicies.append(saved)
            }
        }
        syncDiagnostics()
    }

    public func answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision) async {
        if await client.answerBrowserOriginApproval(requestId: requestId, decision: decision) {
            needsYouItems.removeAll { $0.requestId == requestId && $0.desktopOutcome == nil }
            tabBindings = await client.refreshTabBindings()
        }
        syncDiagnostics()
    }

    public func refreshTabBindings() async {
        tabBindings = await client.refreshTabBindings()
        syncDiagnostics()
    }

    public func fetchArtifact(
        artifactId: String,
        expectedSha256: String,
        maxBytes: UInt64 = maxMobileArtifactBytes
    ) async throws -> ArtifactBytesResult {
        guard maxBytes > 0, maxBytes <= maxMobileArtifactBytes else {
            let error = AkortBridgeError.invalidArgument(message: "maxBytes must be between 1 and \(maxMobileArtifactBytes)")
            lastBridgeError = error.errorDescription
            throw error
        }
        do {
            let result = try await client.fetchArtifact(artifactId: artifactId, expectedSha256: expectedSha256, maxBytes: maxBytes)
            syncDiagnostics()
            return result
        } catch {
            lastBridgeError = error.localizedDescription
            throw error
        }
    }

    public func latestHandoff(threadId: String) -> HandoffNoticeRecord? {
        client.latestHandoff(threadId: threadId)
    }

    public func switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy) async {
        _ = await client.switchAgentRoute(agentId: agentId, target: target, applyTiming: applyTiming, contextPolicy: contextPolicy)
        syncDiagnostics()
    }

    public func restartAgent(agentId: String, contextPolicy: ContextPolicy) async {
        _ = await client.restartAgent(agentId: agentId, contextPolicy: contextPolicy)
        syncDiagnostics()
    }

    public func failbackAgent(agentId: String, pinGeneration: UInt64) async {
        _ = await client.failbackAgent(agentId: agentId, pinGeneration: pinGeneration)
        syncDiagnostics()
    }

    public func handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: UInt64) async {
        _ = await client.handoffMission(
            missionId: missionId,
            destinationEnvironmentId: destinationEnvironmentId,
            checkpoint: checkpoint,
            handoffFence: handoffFence
        )
        syncDiagnostics()
    }

    public func refreshDesignGate(nodeId: String) async {
        if let gate = await client.refreshDesignGate(nodeId: nodeId) {
            if let idx = designGates.firstIndex(where: { $0.nodeId == gate.nodeId }) {
                designGates[idx] = gate
            } else {
                designGates.append(gate)
            }
            if let artifact = gate.artifact {
                if let idx = designArtifacts.firstIndex(where: { $0.id == artifact.id }) {
                    designArtifacts[idx] = artifact
                } else {
                    designArtifacts.append(artifact)
                }
            }
        }
        syncDiagnostics()
    }

    public func approveDesign(nodeId: String, reviewedStructuralRevision: UInt64, artifactRevision: UInt64, contentDigest: String) async {
        if await client.approveDesign(
            nodeId: nodeId,
            reviewedStructuralRevision: reviewedStructuralRevision,
            artifactRevision: artifactRevision,
            contentDigest: contentDigest
        ) {
            await refreshDesignGate(nodeId: nodeId)
        }
        syncDiagnostics()
    }

    public func reviseDesign(nodeId: String, reviewedStructuralRevision: UInt64, artifactRevision: UInt64, feedback: String) async {
        if await client.reviseDesign(
            nodeId: nodeId,
            reviewedStructuralRevision: reviewedStructuralRevision,
            artifactRevision: artifactRevision,
            feedback: feedback
        ) {
            await refreshDesignGate(nodeId: nodeId)
        }
        syncDiagnostics()
    }

    public func waiveDesignGate(nodeId: String, reviewedStructuralRevision: UInt64, reason: String) async {
        if await client.waiveDesignGate(
            nodeId: nodeId,
            reviewedStructuralRevision: reviewedStructuralRevision,
            reason: reason
        ) {
            await refreshDesignGate(nodeId: nodeId)
        }
        syncDiagnostics()
    }

    public func adoptAgent(nodeId: String, agentId: String) async {
        if await client.adoptAgent(nodeId: nodeId, agentId: agentId) {
            planAdoptions = await client.fetchPlanAdoptions()
        }
        syncDiagnostics()
    }

    @discardableResult
    public func inspectLane(nodeId: String) async -> LaneInspectionRecord? {
        let inspection = await client.inspectLane(nodeId: nodeId)
        syncDiagnostics()
        return inspection
    }

    public func refreshThreadReadGrants() async {
        threadReadGrants = await client.refreshThreadReadGrants()
        syncDiagnostics()
    }

    public func createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind) async {
        if await client.createThreadReadGrant(threadId: threadId, granteeId: granteeId, granteeKind: granteeKind) {
            threadReadGrants = await client.refreshThreadReadGrants()
        }
        syncDiagnostics()
    }

    public func revokeThreadReadGrant(grantId: String) async {
        if await client.revokeThreadReadGrant(grantId: grantId) {
            threadReadGrants = await client.refreshThreadReadGrants()
        }
        syncDiagnostics()
    }

    public func refreshMissionRoi(missionId: String) async {
        if let summary = await client.refreshMissionRoi(missionId: missionId) {
            missionRoiSummaries[summary.missionId] = summary
        }
        delegationEfficiency = await client.fetchDelegationEfficiency()
        syncDiagnostics()
    }

    public func refreshDocs(projectId: String, kind: DocKind? = nil) async {
        docsIndex = await client.refreshDocs(projectId: projectId, kind: kind)
        syncDiagnostics()
    }

    public func searchDocs(projectId: String, query: String, kind: DocKind? = nil) async -> [DocSectionHitRecord] {
        let hits = await client.searchDocs(projectId: projectId, query: query, kind: kind)
        syncDiagnostics()
        return hits
    }

    public func readDoc(projectId: String, docId: String, tocOnly: Bool = false, section: String? = nil) async -> DocReadResultRecord? {
        let result = await client.readDoc(projectId: projectId, docId: docId, tocOnly: tocOnly, section: section)
        syncDiagnostics()
        return result
    }

    public func refreshStaleDocs(projectId: String) async {
        staleDocs = await client.refreshStaleDocs(projectId: projectId)
        syncDiagnostics()
    }

    public func docsForFiles(projectId: String, paths: [String]) async -> DocsForFilesResultRecord {
        let result = await client.docsForFiles(projectId: projectId, paths: paths)
        syncDiagnostics()
        return result
    }

    @discardableResult
    public func markDocVerified(projectId: String, docId: String, commit: String) async -> Bool {
        let ok = await client.markDocVerified(projectId: projectId, docId: docId, commit: commit)
        if ok {
            await refreshDocs(projectId: projectId)
            await refreshStaleDocs(projectId: projectId)
        }
        syncDiagnostics()
        return ok
    }

    @discardableResult
    public func upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: UInt64) async -> Bool {
        let ok = await client.upsertDoc(projectId: projectId, relPath: relPath, markdown: markdown, expectedRevision: expectedRevision)
        if ok {
            await refreshDocs(projectId: projectId)
            await refreshStaleDocs(projectId: projectId)
        }
        syncDiagnostics()
        return ok
    }

    @discardableResult
    public func rebuildDocsIndex(projectId: String) async -> Bool {
        let ok = await client.rebuildDocsIndex(projectId: projectId)
        if ok {
            await refreshDocs(projectId: projectId)
            await refreshStaleDocs(projectId: projectId)
        }
        syncDiagnostics()
        return ok
    }

    public func refreshUpdateStatus() async {
        updateStatus = await client.refreshUpdateStatus()
        syncDiagnostics()
    }

    public func checkForUpdate(manifestUrl: String? = nil) async {
        if await client.checkForUpdate(manifestUrl: manifestUrl) {
            updateStatus = await client.refreshUpdateStatus()
        }
        syncDiagnostics()
    }

    public func stageUpdate(version: String) async {
        if await client.stageUpdate(version: version) {
            updateStatus = await client.refreshUpdateStatus()
        }
        syncDiagnostics()
    }

    public func applyUpdate(
        version: String,
        target: UpdateApplyTarget? = nil,
        drainMode: UpdateDrainMode? = nil,
        graceSecs: UInt32? = nil
    ) async {
        if await client.applyUpdate(version: version, target: target, drainMode: drainMode, graceSecs: graceSecs) {
            updateStatus = await client.refreshUpdateStatus()
        }
        syncDiagnostics()
    }

    public func cancelUpdate(version: String? = nil) async {
        if await client.cancelUpdate(version: version) {
            updateStatus = await client.refreshUpdateStatus()
        }
        syncDiagnostics()
    }

    public func saveUpdatePolicy(_ policy: UpdatePolicyRecord) async {
        if await client.saveUpdatePolicy(policy) {
            updateStatus = await client.refreshUpdateStatus()
        }
        syncDiagnostics()
    }

    public func cancelOutboxEntry(clientRequestId: String) async {
        let cancelled = await client.cancelOutboxEntry(clientRequestId: clientRequestId)
        if cancelled {
            pendingOutbox.removeAll { $0.clientRequestId == clientRequestId }
        }
        await reloadOutboxFromClient()
        syncDiagnostics()
        if !cancelled {
            lastBridgeError = client.lastError ?? String(localized: "This queued message could not be cancelled.")
        }
    }

    public func editOutboxEntry(clientRequestId: String, newBody: String) async {
        let trimmed = newBody.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }
        let updated = await client.editOutboxEntry(clientRequestId: clientRequestId, newBody: trimmed)
        if let updated, let idx = pendingOutbox.firstIndex(where: { $0.clientRequestId == clientRequestId }) {
            pendingOutbox[idx] = updated
        }
        await reloadOutboxFromClient()
        syncDiagnostics()
        if updated == nil {
            lastBridgeError = client.lastError ?? String(localized: "This queued message could not be edited.")
        }
    }

    private func reloadOutboxFromClient() async {
        guard !(client is ShadowAkortMobileClient) else { return }
        pendingOutbox = await client.fetchOutbox()
    }

    public func flushOutbox() async {
        pendingOutbox = await client.flushOutbox()
        syncDiagnostics()
    }

    public func beginPairingQr(qrText: String, address: String = "") async {
        pendingPairing = await client.beginPairingQr(qrText: qrText, address: address)
        syncDiagnostics()
    }

    public func beginPairingTyped(address: String, code: String) async {
        pendingPairing = await client.beginPairingTyped(address: address, code: code)
        syncDiagnostics()
    }

    public func confirmPairing(pendingId: String? = nil) async {
        guard let pendingId = pendingId ?? pendingPairing?.pendingId else { return }
        if let pairedHost = await client.confirmPairing(pendingId: pendingId) {
            pendingPairing = nil
            pairedHosts = await client.listPairedHosts()
            if !client.hasActiveSession {
                await connectHost(envId: pairedHost.envId)
            }
        }
        syncDiagnostics()
    }

    public func rejectPairing(pendingId: String? = nil) async {
        guard let pendingId = pendingId ?? pendingPairing?.pendingId else { return }
        if await client.rejectPairing(pendingId: pendingId) {
            pendingPairing = nil
        }
        syncDiagnostics()
    }

    public func forgetHost(envId: String) async {
        if await client.forgetHost(envId: envId) {
            pairedHosts = await client.listPairedHosts()
        }
        syncDiagnostics()
    }

    public func enableCoordination(envId: String, coordinationUrl: String) async {
        _ = await client.enableCoordination(envId: envId, coordinationUrl: coordinationUrl)
        pairedHosts = await client.listPairedHosts()
        syncDiagnostics()
    }

    public func disableCoordination(envId: String) async {
        _ = await client.disableCoordination(envId: envId)
        pairedHosts = await client.listPairedHosts()
        syncDiagnostics()
    }

    public func enableDirectPublic(envId: String, endpoint: String, allowedCidrs: [String], riskAcknowledged: Bool) async {
        _ = await client.enableDirectPublic(
            envId: envId,
            endpoint: endpoint,
            allowedCidrs: allowedCidrs,
            riskAcknowledged: riskAcknowledged
        )
        pairedHosts = await client.listPairedHosts()
        syncDiagnostics()
    }

    public func disableDirectPublic(envId: String) async {
        _ = await client.disableDirectPublic(envId: envId)
        pairedHosts = await client.listPairedHosts()
        syncDiagnostics()
    }

    public func setRouteOrder(envId: String, order: [RouteMode]) async {
        _ = await client.setRouteOrder(envId: envId, order: order)
        pairedHosts = await client.listPairedHosts()
        syncDiagnostics()
    }

    public func discardRetiredIntents(envId: String, clientRequestIds: [String]) async {
        guard !clientRequestIds.isEmpty else { return }
        _ = await client.discardRetiredIntents(envId: envId, clientRequestIds: clientRequestIds)
        pairedHosts = await client.listPairedHosts()
        syncDiagnostics()
    }

    public func fetchRetiredIntents(envId: String) async throws -> [PendingOutboxItem] {
        try await client.fetchRetiredIntents(envId: envId)
    }

    public var selectedDesignGate: DesignGateRecord? {
        guard let nodeId = selectedNodeId else { return nil }
        return designGates.first { $0.nodeId == nodeId }
    }
}

#if canImport(AkortMobileFFI)

public final class KeychainSecureSecretStore: SecureSecretStore, @unchecked Sendable {
    public let service: String
    public let accessGroup: String?
    private let lock = NSLock()

    public init(service: String = "dev.akort.mobile.secrets", accessGroup: String? = nil) {
        self.service = service
        self.accessGroup = accessGroup
    }

    private func baseQuery(for key: String) -> [String: Any] {
        var query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: key
        ]
        if let accessGroup {
            query[kSecAttrAccessGroup as String] = accessGroup
        }
        return query
    }

    private func storageError(_ operation: String, status: OSStatus) -> MobileError {
        if let detail = SecCopyErrorMessageString(status, nil) as String? {
            return MobileError.Storage(message: "Keychain \(operation) failed (\(status)): \(detail)")
        }
        return MobileError.Storage(message: "Keychain \(operation) failed with OSStatus \(status)")
    }

    public func getSecret(key: String) throws -> String? {
        try lock.withLock {
            var query = baseQuery(for: key)
            query[kSecReturnData as String] = kCFBooleanTrue as Any
            query[kSecMatchLimit as String] = kSecMatchLimitOne
            var item: CFTypeRef?
            let status = SecItemCopyMatching(query as CFDictionary, &item)
            if status == errSecItemNotFound {
                return nil
            }
            guard status == errSecSuccess else {
                throw storageError("getSecret", status: status)
            }
            guard let data = item as? Data, let value = String(data: data, encoding: .utf8) else {
                throw MobileError.Storage(message: "Keychain item for key '\(key)' is not valid UTF-8 data")
            }
            return value
        }
    }

    public func setSecret(key: String, value: String) throws {
        try lock.withLock {
            let data = Data(value.utf8)
            let query = baseQuery(for: key)
            var addQuery = query
            addQuery[kSecValueData as String] = data
            addQuery[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
            let addStatus = SecItemAdd(addQuery as CFDictionary, nil)
            if addStatus == errSecSuccess {
                return
            }
            if addStatus == errSecDuplicateItem {
                let attributesToUpdate: [String: Any] = [
                    kSecValueData as String: data,
                    kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
                ]
                let updateStatus = SecItemUpdate(query as CFDictionary, attributesToUpdate as CFDictionary)
                if updateStatus == errSecSuccess {
                    return
                }
                throw storageError("setSecret(update)", status: updateStatus)
            }
            throw storageError("setSecret(add)", status: addStatus)
        }
    }

    public func deleteSecret(key: String) throws {
        try lock.withLock {
            let status = SecItemDelete(baseQuery(for: key) as CFDictionary)
            if status == errSecSuccess || status == errSecItemNotFound {
                return
            }
            throw storageError("deleteSecret", status: status)
        }
    }
}

private final class FfiSnapshotRelay: MobileObserver, @unchecked Sendable {
    weak var owner: FfiAkortMobileClient?
    let generation: UInt64

    init(owner: FfiAkortMobileClient, generation: UInt64) {
        self.owner = owner
        self.generation = generation
    }

    func onSnapshot(snapshot: MobileSnapshot) {
        owner?.receive(snapshot, generation: generation)
    }
}

private struct OpenMissionInterest {
    let missionId: String
    let rootAgentId: String
}

public final class FfiAkortMobileClient: AkortMobileClient, @unchecked Sendable {
    private let hosts: MobileHosts?
    private let lock = NSLock()
    private let snapshotLoadLock = NSLock()
    private var storedError: String?
    // Kept apart from storedError, which the next successful call clears.
    private var storedHostsError: String?
    private var storedStaleCollections: Set<String> = []
    private var storedOutboxError: String?
    private var activeMode: BackendMode
    private var activeSession: MobileSession?
    private var activeEnvironmentId: String
    private var subscriptionId: UInt64?
    private var sessionGeneration: UInt64 = 0
    private var cachedSnapshot: MobileSnapshot?
    private var openMission: OpenMissionInterest?
    private var openThreadId: String?
    private var changeHandler: (@Sendable () -> Void)?
    private var lastConfirmedFallbackPolicy: FallbackPolicy?

    private func withStateLock<T>(_ body: () throws -> T) rethrows -> T {
        lock.lock()
        defer { lock.unlock() }
        return try body()
    }

    public var lastError: String? {
        withStateLock { storedError ?? storedHostsError ?? storedOutboxError }
    }

    public var staleCollections: Set<String> {
        withStateLock { storedStaleCollections }
    }

    public var mode: BackendMode {
        withStateLock { activeMode }
    }

    public var hasActiveSession: Bool {
        withStateLock { activeSession != nil }
    }

    public var isOfflineSession: Bool {
        guard let session else { return true }
        return session.isOffline()
    }

    private var session: MobileSession? {
        withStateLock { activeSession }
    }

    private var environmentId: String {
        withStateLock { activeEnvironmentId }
    }

    public var sessionEnvironmentId: String { environmentId }

    public func newRequestId() -> String {
        AkortMobileFFI.newRequestId()
    }

    public static func connectPaired(
        storageDir: String?,
        deviceId: String,
        principalId: String,
        deviceLabel: String,
        initialEnvId: String?,
        secretStore: SecureSecretStore = KeychainSecureSecretStore()
    ) throws -> FfiAkortMobileClient {
        let hosts = try MobileHosts.open(
            storageDir: storageDir,
            deviceId: deviceId,
            principalId: principalId,
            deviceLabel: deviceLabel,
            secretStore: secretStore
        )
        let envId = try initialEnvId ?? hosts.hosts().first(where: { $0.status == .ready })?.envId
        return FfiAkortMobileClient(mode: .paired, session: nil, hosts: hosts, environmentId: envId ?? "")
    }

    public static func connect(
        mode: BackendMode,
        environmentId: String,
        principalId: String,
        deviceId: String,
        storageDir: String?,
        secretStore: SecureSecretStore = KeychainSecureSecretStore()
    ) throws -> FfiAkortMobileClient {
        let ffiMode: MobileBackendMode
        switch mode {
        case .shadow:
            ffiMode = .shadow
        case .grpc(let endpoint):
            ffiMode = .grpc(endpoint: endpoint)
        case .paired:
            return try connectPaired(
                storageDir: storageDir,
                deviceId: deviceId,
                principalId: principalId,
                deviceLabel: deviceId,
                initialEnvId: environmentId.isEmpty ? nil : environmentId,
                secretStore: secretStore
            )
        }
        let session = try MobileSession.connect(
            mode: ffiMode,
            environmentId: environmentId,
            principalId: principalId,
            deviceId: deviceId,
            storageDir: storageDir
        )
        let hosts = try MobileHosts.open(
            storageDir: storageDir,
            deviceId: deviceId,
            principalId: principalId,
            deviceLabel: deviceId,
            secretStore: secretStore
        )
        return FfiAkortMobileClient(
            mode: mode,
            session: session,
            hosts: hosts,
            environmentId: environmentId
        )
    }

    public init(mode: BackendMode, session: MobileSession?, hosts: MobileHosts?, environmentId: String) {
        self.activeMode = mode
        self.hosts = hosts
        self.activeEnvironmentId = environmentId
        adopt(session, environmentId: environmentId, mode: mode)
    }

    deinit {
        adopt(nil, environmentId: "", mode: .paired)
    }

    private func adopt(_ next: MobileSession?, environmentId: String, mode: BackendMode) {
        let (previous, previousSubscription, previousMission, previousThread, generation) = withStateLock {
            let captured = (activeSession, subscriptionId, openMission, openThreadId)
            activeSession = next
            activeEnvironmentId = environmentId
            activeMode = mode
            subscriptionId = nil
            cachedSnapshot = nil
            storedOutboxError = nil
            openMission = nil
            openThreadId = nil
            lastConfirmedFallbackPolicy = nil
            sessionGeneration &+= 1
            return (captured.0, captured.1, captured.2, captured.3, sessionGeneration)
        }

        if let previous, previous !== next {
            if let previousSubscription {
                previous.unsubscribe(subscriptionId: previousSubscription)
            }
            if let previousMission {
                previous.closeMissionTree(missionId: previousMission.missionId)
            }
            if let previousThread {
                previous.closeThreadTranscript(threadId: previousThread)
                previous.closeThreadQueue(threadId: previousThread)
            }
            previous.close()
        }
        guard let next else { return }
        let relay = FfiSnapshotRelay(owner: self, generation: generation)
        let subscription = perform { try next.subscribe(observer: relay) }
        let adopted = withStateLock {
            guard sessionGeneration == generation else { return false }
            subscriptionId = subscription
            return true
        }
        if !adopted, let subscription {
            next.unsubscribe(subscriptionId: subscription)
        }
    }

    fileprivate func receive(_ snapshot: MobileSnapshot, generation: UInt64) {
        let handler: (@Sendable () -> Void)? = withStateLock {
            guard generation == sessionGeneration else { return nil }
            storeLocked(snapshot)
            return changeHandler
        }
        handler?()
    }

    private func storeLocked(_ snapshot: MobileSnapshot) {
        if let cached = cachedSnapshot, cached.revision > snapshot.revision {
            return
        }
        cachedSnapshot = snapshot
        storedStaleCollections = Set(snapshot.staleCollections)
        storedOutboxError = snapshot.outboxError
    }

    private func currentSnapshot() -> MobileSnapshot? {
        if let cached = withStateLock({ cachedSnapshot }) {
            return cached
        }
        return snapshotLoadLock.withLock {
            let (cached, session, generation) = withStateLock { (cachedSnapshot, activeSession, sessionGeneration) }
            if let cached {
                return cached
            }
            guard let session else { return nil }
            let snapshot = session.snapshot()
            withStateLock {
                if generation == sessionGeneration {
                    storeLocked(snapshot)
                }
            }
            return snapshot
        }
    }

    private func invalidateSnapshot() {
        withStateLock { cachedSnapshot = nil }
    }

    public func setChangeHandler(_ handler: (@Sendable () -> Void)?) {
        withStateLock { changeHandler = handler }
    }

    public func refreshSnapshot() async {
        invalidateSnapshot()
        _ = currentSnapshot()
    }

    private func connectHostNow(envId: String) -> Bool {
        guard let hosts else {
            recordMessage(String(localized: "No paired hosts are available on this device."))
            return false
        }
        guard let known = perform({ try hosts.host(envId: envId) }) else { return false }
        guard let next = perform({ try hosts.connectHost(envId: envId) }) else { return false }
        let nextMode: BackendMode
        if let host = known {
            nextMode = .grpc(endpoint: host.address ?? host.modes.directEndpoint ?? host.modes.coordinationUrl ?? host.envId)
        } else {
            nextMode = mode
        }
        adopt(next, environmentId: envId, mode: nextMode)
        return true
    }

    public func connectHost(envId: String) async -> Bool {
        await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async { [self] in
                continuation.resume(returning: self.connectHostNow(envId: envId))
            }
        }
    }

    public func selectHost(envId: String) async -> Bool {
        if envId == environmentId, session != nil {
            return true
        }
        return await connectHost(envId: envId)
    }

    public func openMissionTree(missionId: String) async {
        guard let session else { return }
        let rootAgentId = currentSnapshot()?.missions.first(where: { $0.id == missionId })?.rootId ?? missionId
        let interest = OpenMissionInterest(missionId: missionId, rootAgentId: rootAgentId)
        let previous = withStateLock {
            let previous = openMission
            openMission = interest
            return previous
        }
        if let previous {
            guard previous.missionId != missionId || previous.rootAgentId != rootAgentId else { return }
            session.closeMissionTree(missionId: previous.missionId)
        }
        session.openMissionTree(missionId: missionId, rootAgentId: rootAgentId)
    }

    public func closeMissionTree(missionId: String) async {
        guard let session else { return }
        let isOpen = withStateLock {
            guard openMission?.missionId == missionId else { return false }
            openMission = nil
            return true
        }
        if isOpen {
            session.closeMissionTree(missionId: missionId)
        }
    }

    public func openThread(threadId: String) async {
        guard let session else { return }
        let previous = withStateLock {
            let previous = openThreadId
            openThreadId = threadId
            return previous
        }
        if previous == threadId { return }
        if let previous {
            session.closeThreadTranscript(threadId: previous)
            session.closeThreadQueue(threadId: previous)
        }
        session.openThreadTranscript(threadId: threadId)
        session.openThreadQueue(threadId: threadId)
    }

    public func closeThread(threadId: String) async {
        guard let session else { return }
        let isOpen = withStateLock {
            guard openThreadId == threadId else { return false }
            openThreadId = nil
            return true
        }
        if isOpen {
            session.closeThreadTranscript(threadId: threadId)
            session.closeThreadQueue(threadId: threadId)
        }
    }

    private func mapReceipt(_ receipt: MobileReceipt) -> ReceiptRecord {
        let phase: ReceiptPhase
        switch receipt.phase {
        case .accepted: phase = .accepted
        case .completed: phase = .completed
        case .rejected: phase = .rejected
        case .failed: phase = .failed
        case .pendingOffline: phase = .pendingOffline
        }
        return ReceiptRecord(
            clientRequestId: receipt.clientRequestId,
            phase: phase,
            revision: receipt.revision,
            resultId: receipt.resultId,
            issueCode: receipt.issueCode
        )
    }

    private func mobileSteerMethod(_ method: SteerMethod) -> MobileSteerMethod {
        switch method {
        case .sendNow: .sendNow
        case .safeRestart: .safeRestart
        }
    }

    private func mobilePushPlatform(_ platform: PushPlatform) -> MobilePushPlatform {
        switch platform {
        case .ios: .ios
        case .android: .android
        }
    }

    private func mobilePushPrivacy(_ privacy: PushPrivacy) -> MobilePushPrivacy {
        switch privacy {
        case .generic: .generic
        case .typed: .typed
        }
    }

    private func mapPairedDevice(_ device: MobilePairedDevice) -> PairedDeviceRecord {
        PairedDeviceRecord(
            id: device.id,
            revision: device.revision,
            label: device.label,
            principalId: device.principalId,
            platformKey: device.platformKey,
            pairedAtMs: device.pairedAtMs,
            lastSeenMs: device.lastSeenMs,
            revoked: device.revoked
        )
    }

    private func mapMarker(_ marker: MobileMarker) -> MarkerRecord {
        MarkerRecord(
            id: marker.id,
            revision: marker.revision,
            threadId: marker.threadId,
            turnId: marker.turnId,
            ordinal: marker.ordinal,
            label: marker.label,
            occurredAtMs: marker.occurredAtMs
        )
    }

    public func sendMessage(environmentId: String, threadId: String, text: String) async throws -> ReceiptRecord {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        do {
            let receipt = try session.sendMessage(environmentId: environmentId, threadId: threadId, text: text)
            clearError()
            _ = accepted(receipt)
            return mapReceipt(receipt)
        } catch {
            record(error)
            throw error
        }
    }

    public func queueDraft(environmentId: String, threadId: String, text: String, clientRequestId: String) async throws {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        do {
            try session.queueDraft(
                environmentId: environmentId,
                threadId: threadId,
                text: text,
                clientRequestId: clientRequestId
            )
            clearError()
            invalidateSnapshot()
        } catch {
            record(error)
            throw error
        }
    }

    public func deliverDraft(environmentId: String, clientRequestId: String) async throws -> ReceiptRecord {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        do {
            let receipt = try session.deliverDraft(environmentId: environmentId, clientRequestId: clientRequestId)
            clearError()
            invalidateSnapshot()
            _ = accepted(receipt)
            return mapReceipt(receipt)
        } catch {
            record(error)
            throw error
        }
    }

    public func steerAgent(agentId: String, turnId: String, method: SteerMethod, text: String?, promoteItemId: String?) async throws -> ReceiptRecord {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        do {
            let receipt = try session.steerAgent(
                agentId: agentId,
                turnId: turnId,
                method: mobileSteerMethod(method),
                text: text,
                promoteItemId: promoteItemId
            )
            clearError()
            _ = accepted(receipt)
            return mapReceipt(receipt)
        } catch {
            record(error)
            throw error
        }
    }

    public func stopAgent(agentId: String, turnId: String) async throws -> ReceiptRecord {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        do {
            let receipt = try session.stopAgent(agentId: agentId, turnId: turnId)
            clearError()
            _ = accepted(receipt)
            return mapReceipt(receipt)
        } catch {
            record(error)
            throw error
        }
    }

    public func pauseMission(missionId: String) async throws -> ReceiptRecord {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        do {
            let receipt = try session.pauseTree(missionId: missionId)
            clearError()
            _ = accepted(receipt)
            return mapReceipt(receipt)
        } catch {
            record(error)
            throw error
        }
    }

    public func resumeMission(missionId: String) async throws -> ReceiptRecord {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        do {
            let receipt = try session.resumeTree(missionId: missionId)
            clearError()
            _ = accepted(receipt)
            return mapReceipt(receipt)
        } catch {
            record(error)
            throw error
        }
    }

    public func revokeDevice(deviceId: String) async throws -> ReceiptRecord {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        do {
            let receipt = try session.revokeDevice(deviceId: deviceId)
            clearError()
            _ = accepted(receipt)
            return mapReceipt(receipt)
        } catch {
            record(error)
            throw error
        }
    }

    public func suspend() async throws {
        guard let session else { return }
        do {
            try session.suspend()
            clearError()
        } catch {
            record(error)
            throw error
        }
    }

    public func resume() async throws {
        guard let session else { return }
        do {
            try session.resume()
            clearError()
        } catch {
            record(error)
            throw error
        }
    }

    public func isSuspended() async -> Bool {
        session?.isSuspended() ?? false
    }

    public func registerPushToken(platform: PushPlatform, token: String, privacy: PushPrivacy) async throws -> ReceiptRecord {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        do {
            let receipt = try session.registerPushToken(
                platform: mobilePushPlatform(platform),
                token: token,
                privacy: mobilePushPrivacy(privacy)
            )
            clearError()
            _ = accepted(receipt)
            return mapReceipt(receipt)
        } catch {
            record(error)
            throw error
        }
    }

    public func unregisterPushToken(platform: PushPlatform?) async throws -> ReceiptRecord {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        do {
            let receipt = try session.unregisterPushToken(platform: platform.map(mobilePushPlatform))
            clearError()
            _ = accepted(receipt)
            return mapReceipt(receipt)
        } catch {
            record(error)
            throw error
        }
    }

    public func parseDeepLink(url: String) throws -> DeepLinkTarget {
        try AkortDeepLinkParser.parse(url: url)
    }

    public func listTranscriptPage(
        threadId: String,
        pageSize: UInt32,
        pageToken: String,
        afterOrdinal: UInt64?,
        tail: UInt32?,
        maxTokens: UInt32?,
        maxItems: UInt32?
    ) async -> TranscriptPageRecord {
        guard let session else { return TranscriptPageRecord(items: []) }
        guard let page = perform({
            try session.listTranscriptPage(
                threadId: threadId,
                pageSize: pageSize,
                pageToken: pageToken,
                afterOrdinal: afterOrdinal,
                tail: tail,
                maxTokens: maxTokens,
                maxItems: maxItems
            )
        }) else {
            return TranscriptPageRecord(items: [])
        }
        return TranscriptPageRecord(
            items: page.items.map(mapTranscriptItem),
            nextPageToken: page.nextPageToken,
            hasMore: page.hasMore,
            truncated: page.truncated,
            nextAfterOrdinal: page.nextAfterOrdinal
        )
    }

    public func listMissionsPage(projectId: String?, pageSize: UInt32, pageToken: String) async -> MissionsPageRecord {
        guard let session else { return MissionsPageRecord(rows: []) }
        guard let page = perform({
            try session.listMissionsPage(projectId: projectId, pageSize: pageSize, pageToken: pageToken)
        }) else {
            return MissionsPageRecord(rows: [])
        }
        let snapshot = currentSnapshot()
        return MissionsPageRecord(
            rows: page.rows.map { mapMission($0, snapshot: snapshot) },
            nextPageToken: page.nextPageToken,
            hasMore: page.hasMore
        )
    }

    public func listRequestsPage(missionId: String?, pageSize: UInt32, pageToken: String) async -> RequestsPageRecord {
        guard let session else { return RequestsPageRecord(rows: []) }
        guard let page = perform({
            try session.listRequestsPage(missionId: missionId, pageSize: pageSize, pageToken: pageToken)
        }) else {
            return RequestsPageRecord(rows: [])
        }
        let envId = environmentId
        return RequestsPageRecord(
            rows: page.rows.map { mapNeedsYou($0, environmentId: envId) },
            nextPageToken: page.nextPageToken,
            hasMore: page.hasMore
        )
    }

    public func listDevicesPage(pageSize: UInt32, pageToken: String) async -> DevicesPageRecord {
        guard let session else { return DevicesPageRecord(rows: []) }
        guard let page = perform({
            try session.listDevicesPage(pageSize: pageSize, pageToken: pageToken)
        }) else {
            return DevicesPageRecord(rows: [])
        }
        return DevicesPageRecord(
            rows: page.rows.map(mapPairedDevice),
            nextPageToken: page.nextPageToken,
            hasMore: page.hasMore
        )
    }

    public func listMarkersPage(threadId: String, pageToken: String?) async -> MarkersPageRecord {
        guard let session else { return MarkersPageRecord(rows: []) }
        guard let page = perform({
            try session.listMarkersPage(threadId: threadId, pageToken: pageToken)
        }) else {
            return MarkersPageRecord(rows: [])
        }
        return MarkersPageRecord(
            rows: page.rows.map(mapMarker),
            complete: page.complete,
            nextPageToken: page.nextPageToken
        )
    }

    public func answerRequest(requestId: String, answer: String, optionKey: String?) async throws -> ReceiptRecord {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        let mobileAnswer: MobileRequestAnswer = optionKey.map { .optionKey(key: $0) } ?? .customText(text: answer)
        do {
            let receipt = try session.answerRequest(requestId: requestId, answer: mobileAnswer)
            clearError()
            _ = accepted(receipt)
            return mapReceipt(receipt)
        } catch {
            record(error)
            throw error
        }
    }

    public func fetchOutbox() async -> [PendingOutboxItem] {
        currentSnapshot()?.outbox.map(mapOutbox) ?? []
    }

    private func mapCapabilitySupport(_ value: MobileCapabilitySupport) -> CapabilitySupport {
        switch value {
        case .supported: .supported
        case .partial: .partial
        case .unavailable: .unavailable
        case .unknown: .unknown
        }
    }

    private func mapHarness(_ row: MobileHarnessRow, capabilities: [MobileCapabilitySupport]? = nil) -> HarnessCapabilityRow {
        let statusLabel: String
        switch row.status {
        case .connected: statusLabel = String(localized: "Connected")
        case .available: statusLabel = String(localized: "Available")
        case .disabled: statusLabel = String(localized: "Disabled")
        }
        return HarnessCapabilityRow(
            id: row.harnessKey,
            name: row.displayName,
            statusLabel: statusLabel,
            fields: (capabilities ?? row.capabilities).map(mapCapabilitySupport)
        )
    }

    public func refreshHarnessCapabilities(harnessKey: String) async -> HarnessCapabilityRow? {
        guard let session else { return nil }
        guard let fields = perform({ try session.refreshHarnessCapabilities(harnessKey: harnessKey) }) else { return nil }
        invalidateSnapshot()
        guard let row = currentSnapshot()?.harnesses.first(where: { $0.harnessKey == harnessKey }) else { return nil }
        return mapHarness(row, capabilities: fields)
    }

    private static var sessionUnavailableMessage: String {
        String(localized: "No host session is connected.")
    }

    private func record(_ error: Error) {
        withStateLock { storedError = error.localizedDescription }
    }

    private func recordMessage(_ message: String) {
        withStateLock { storedError = message }
    }

    private func clearError() {
        withStateLock { storedError = nil }
    }

    @discardableResult
    private func perform<T>(_ body: () throws -> T) -> T? {
        do {
            let value = try body()
            clearError()
            return value
        } catch {
            record(error)
            return nil
        }
    }

    private func accepted(_ receipt: MobileReceipt?) -> Bool {
        guard let receipt else { return false }
        let mapped = mapReceipt(receipt)
        guard mapped.phase.isSuccess else {
            recordMessage(mapped.failureMessage)
            return false
        }
        invalidateSnapshot()
        return true
    }

    private func lifecycleStatus(_ value: MobileAccountLifecycleStatus) -> AccountLifecycleStatus {
        switch value {
        case .active: .active
        case .draining: .draining
        case .cooldown: .cooldown
        case .disabled: .disabled
        case .disconnected: .disconnected
        }
    }

    private func mobileLifecycleStatus(_ value: AccountLifecycleStatus) -> MobileAccountLifecycleStatus {
        switch value {
        case .active: .active
        case .draining: .draining
        case .cooldown: .cooldown
        case .disabled: .disabled
        case .disconnected: .disconnected
        }
    }

    private func drainPolicy(_ value: AccountDrainPolicy) -> MobileAccountDrainPolicy {
        switch value {
        case .keepPins: .keepPins
        case .forceMigratePins: .forceMigratePins
        }
    }

    private func agentState(_ value: MobileAgentState) -> AgentState {
        switch value {
        case .running: .running
        case .waiting: .waiting
        case .needsYou: .needsYou
        case .queued: .queued
        case .done: .done
        case .failed: .failed
        case .stopped: .stopped
        }
    }

    private func overlay(_ value: MobileReconnectingOverlay?) -> ReconnectingOverlay? {
        guard let value else { return nil }
        return ReconnectingOverlay(
            attempt: value.attempt,
            probeFailingSecondsAgo: value.sinceMs.map { ms in
                let now = Int64(Date().timeIntervalSince1970 * 1000)
                return UInt64(max(0, now - ms)) / 1000
            }
        )
    }

    private func mapMission(_ mission: MobileMission, snapshot: MobileSnapshot?) -> MissionRow {
        let state: AgentState
        if mission.needsYouCount > 0 {
            state = .needsYou
        } else if mission.failedCount > 0 {
            state = .failed
        } else if mission.runningCount > 0 {
            state = .running
        } else if mission.waitingCount > 0 {
            state = .waiting
        } else if mission.queuedCount > 0 {
            state = .queued
        } else if mission.stoppedCount > 0 {
            state = .stopped
        } else {
            state = .done
        }
        let active = mission.runningCount + mission.waitingCount + mission.needsYouCount + mission.queuedCount
        let rootThread = snapshot?.agents.first(where: { $0.id == mission.rootId })?.threadId ?? mission.rootId
        return MissionRow(
            id: mission.id,
            project: mission.projectId,
            title: mission.title,
            hostBadge: snapshot?.environmentId ?? environmentId,
            state: state,
            overlay: nil,
            activeAgentCount: Int(min(active, UInt64(Int.max))),
            updatedLabel: mission.staleSinceMs == nil ? String(localized: "now") : String(localized: "stale"),
            rootThreadId: rootThread,
            pausePhase: mission.pausePhase
        )
    }

    private func mapAttachment(_ attachment: MobileAttachment) -> AttachmentRecord {
        AttachmentRecord(
            id: attachment.id,
            mediaType: attachment.mediaType,
            byteSize: attachment.byteSize,
            sha256: attachment.sha256,
            name: attachment.name,
            width: attachment.width,
            height: attachment.height,
            artifactId: attachment.artifactId
        )
    }

    private func mapRouteTarget(_ target: MobileRouteTarget) -> RouteTargetRecord {
        RouteTargetRecord(
            environmentId: target.environmentId,
            harnessKey: target.harnessKey,
            modelKey: target.modelKey,
            poolKey: target.poolKey,
            effortKey: target.effortKey,
            executionMode: mapExecutionMode(target.executionMode)
        )
    }

    private func mobileRouteTarget(_ target: RouteTargetRecord) -> MobileRouteTarget {
        MobileRouteTarget(
            environmentId: target.environmentId,
            harnessKey: target.harnessKey,
            modelKey: target.modelKey,
            poolKey: target.poolKey,
            effortKey: target.effortKey,
            executionMode: mobileExecutionMode(target.executionMode)
        )
    }

    private func mapHandoffReason(_ reason: MobileHandoffReason) -> HandoffReason {
        switch reason {
        case .manual: .manual
        case .quota: .quota
        case .outage: .outage
        case .failback: .failback
        }
    }

    private func mapCacheImpact(_ impact: MobileCacheImpact?) -> CacheImpact? {
        guard let impact else { return nil }
        switch impact {
        case .warm: return .warm
        case .partial: return .partial
        case .cold: return .cold
        }
    }

    private func mapContextPolicy(_ policy: MobileContextPolicy?) -> ContextPolicy? {
        guard let policy else { return nil }
        switch policy {
        case .keep: return .keep
        case .compact: return .compact
        case .fresh: return .fresh
        }
    }

    private func mobileContextPolicy(_ policy: ContextPolicy) -> MobileContextPolicy {
        switch policy {
        case .keep: .keep
        case .compact: .compact
        case .fresh: .fresh
        }
    }

    private func mobileApplyTiming(_ timing: ApplyTiming) -> MobileApplyTiming {
        switch timing {
        case .immediate: .immediate
        case .nextTurn: .nextTurn
        }
    }

    private func mapHandoffNotice(_ notice: MobileHandoffNotice) -> HandoffNoticeRecord {
        HandoffNoticeRecord(
            fromRoute: mapRouteTarget(notice.fromRoute),
            toRoute: mapRouteTarget(notice.toRoute),
            reason: mapHandoffReason(notice.reason),
            summaryStats: notice.summaryStats.map {
                HandoffSummaryStatsRecord(
                    turnsCompacted: $0.turnsCompacted,
                    tokensBefore: $0.tokensBefore,
                    tokensAfter: $0.tokensAfter,
                    filesTouched: $0.filesTouched
                )
            },
            cacheImpact: mapCacheImpact(notice.cacheImpact),
            fromAccountKey: notice.fromAccountKey,
            toAccountKey: notice.toAccountKey,
            contextPolicy: mapContextPolicy(notice.contextPolicy),
            pinGeneration: notice.pinGeneration,
            artifactId: notice.artifactId
        )
    }

    private func mapTranscriptItem(_ item: MobileTranscriptItem) -> ThreadMessage {
        var author = String(localized: "Agent")
        var roleBadge = String(localized: "Agent")
        var body = ""
        var isDecision = false
        var isError = false
        var spawnSubtreeNodeId: String? = nil
        var spawnLabel: String? = nil
        var handoff: HandoffNoticeRecord? = nil

        switch item.body {
        case .text(let authorId, let authorRole, let authorLabel, let text, _):
            author = authorLabel ?? authorRole ?? authorId
            roleBadge = authorRole ?? String(localized: "Agent")
            body = text
        case .tool(let toolKey, let summary, let outcome, _):
            author = String(localized: "Tool")
            roleBadge = toolKey
            body = outcome.map { "\(summary) · \($0)" } ?? summary
            isError = outcome?.lowercased().contains("fail") ?? false
        case .spawn(let childAgentId, let roleKey, let title):
            author = String(localized: "Spawn")
            roleBadge = roleKey
            body = title
            spawnSubtreeNodeId = childAgentId
            spawnLabel = title
        case .approval(_, let summary):
            author = String(localized: "Approval")
            roleBadge = String(localized: "Approval")
            body = summary
            isDecision = true
        case .marker(_, let label):
            author = String(localized: "Marker")
            roleBadge = String(localized: "Marker")
            body = label
        case .evidence(let artifactId, let kind):
            author = String(localized: "Evidence")
            roleBadge = kind
            body = artifactId
        case .handoff(let notice):
            author = String(localized: "Handoff")
            roleBadge = String(localized: "Handoff")
            handoff = mapHandoffNotice(notice)
            body = "\(handoff?.fromRoute.harnessKey ?? "") → \(handoff?.toRoute.harnessKey ?? "")"
        case .unknown:
            author = String(localized: "Unknown")
            roleBadge = String(localized: "Unknown")
            body = ""
        }

        let timestamp: String
        if let ms = item.occurredAtMs {
            timestamp = String(ms)
        } else {
            timestamp = String(item.ordinal)
        }
        return ThreadMessage(
            id: item.id,
            author: author,
            roleBadge: roleBadge,
            body: body,
            timestamp: timestamp,
            isDecision: isDecision,
            isError: isError,
            spawnSubtreeNodeId: spawnSubtreeNodeId,
            spawnLabel: spawnLabel,
            ordinal: item.ordinal,
            attachments: item.attachments.map(mapAttachment),
            handoff: handoff,
            turnId: item.turnId
        )
    }

    private func mapNeedsYouKind(_ kind: MobileNeedsYouKind) -> NeedsYouKind {
        switch kind {
        case .modelApproval: .modelApproval
        case .browserOrigin: .browserOrigin
        case .decision: .decision
        case .approval: .approval
        case .escalation: .escalation
        case .grant: .grant
        case .failedCi: .failedCi
        case .other: .other
        case .actionPrompt: .actionPrompt
        }
    }

    private func mapModelApprovalBinding(_ binding: MobileModelApprovalBinding) -> ModelApprovalBindingRecord {
        ModelApprovalBindingRecord(
            routeSpec: binding.routeSpec,
            selectedModel: binding.selectedModel,
            reasoningEffort: binding.reasoningEffort,
            accountId: binding.accountId,
            accountGeneration: binding.accountGeneration,
            policyRevision: binding.policyRevision,
            roleKey: binding.roleKey
        )
    }

    private func mobileModelApprovalBinding(_ binding: ModelApprovalBindingRecord) -> MobileModelApprovalBinding {
        MobileModelApprovalBinding(
            routeSpec: binding.routeSpec,
            selectedModel: binding.selectedModel,
            reasoningEffort: binding.reasoningEffort,
            accountId: binding.accountId,
            accountGeneration: binding.accountGeneration,
            policyRevision: binding.policyRevision,
            roleKey: binding.roleKey
        )
    }

    private func mapModelApprovalDetail(_ detail: MobileModelApprovalDetail) -> ModelApprovalDetailRecord {
        ModelApprovalDetailRecord(
            roleKey: detail.roleKey,
            primaryModel: detail.primaryModel,
            binding: mapModelApprovalBinding(detail.binding)
        )
    }

    private func mapBrowserTabBinding(_ binding: MobileBrowserTabBinding) -> BrowserTabBindingRecord {
        let attachment: BrowserTabAttachment
        switch binding.attachment {
        case .akortTabGroup: attachment = .akortTabGroup
        case .userAttached: attachment = .userAttached
        }
        let approval: ExternalOriginApproval
        switch binding.externalOriginApproval {
        case .notRequired: approval = .notRequired
        case .pending: approval = .pending
        case .approved: approval = .approved
        case .denied: approval = .denied
        }
        return BrowserTabBindingRecord(
            id: binding.id,
            revision: binding.revision,
            actorId: binding.actorId,
            missionId: binding.missionId,
            profileId: binding.profileId,
            tabId: binding.tabId,
            frameId: binding.frameId,
            documentId: binding.documentId,
            origin: binding.origin,
            attachment: attachment,
            externalOriginApproval: approval
        )
    }

    private func mapBrowserOriginDetail(_ detail: MobileBrowserOriginDetail) -> BrowserOriginDetailRecord {
        BrowserOriginDetailRecord(
            binding: detail.binding.map(mapBrowserTabBinding),
            tool: detail.tool,
            targetOrigin: detail.targetOrigin,
            summary: detail.summary
        )
    }

    private func mapNeedsYou(_ request: MobileNeedsYouRequest, environmentId: String) -> NeedsYouItem {
        NeedsYouItem(
            requestId: request.requestId,
            project: "",
            mission: request.missionTitle ?? "",
            agent: request.agentTitle ?? request.agentRole ?? "",
            machine: environmentId,
            ageLabel: String(request.createdAtMs),
            isBlocking: request.blocking,
            title: request.question,
            evidenceSummary: request.detail,
            options: request.options.map {
                NeedsYouOption(id: $0.optionKey, label: $0.label, isRecommended: $0.recommended)
            },
            desktopOutcome: request.resolved ? String(localized: "Resolved") : nil,
            kind: mapNeedsYouKind(request.typedKind),
            modelApproval: request.modelApproval.map(mapModelApprovalDetail),
            browserOrigin: request.browserOrigin.map(mapBrowserOriginDetail)
        )
    }

    private func mapAccount(_ account: MobileAccountRow) -> AccountRecord {
        AccountRecord(
            id: account.id,
            harnessId: account.harnessKey,
            harnessName: account.harnessKey,
            label: account.label,
            status: lifecycleStatus(account.status),
            activePins: Int(min(account.activePins, UInt64(Int.max))),
            pinGeneration: account.revision,
            headroomSummary: account.health,
            resetFiveHour: account.resetsAtMs.map(String.init) ?? String(localized: "Telemetry unknown"),
            resetWeekly: String(localized: "Telemetry unknown"),
            sampleAge: account.measuredAtMs.map(String.init) ?? String(localized: "unknown"),
            rolloverNote: account.pendingStatus.map { lifecycleStatus($0).displayName },
            localSlotsSummary: account.slotsTotal.map { "\(account.slotsUsed ?? 0)/\($0)" }
        )
    }

    private func mapAccountSource(_ source: MobileAccountSourceRow) -> AccountSourceRecord {
        let kind: AccountSourceKind
        switch source.kind {
        case .local: kind = .local
        case .cliProxy: kind = .cliProxy
        case .custom: kind = .custom
        }
        let owner: AccountRefreshOwner
        switch source.refreshOwner {
        case .localHarness: owner = .localHarness
        case .cliProxy: owner = .cliProxy
        case .none: owner = .none
        }
        return AccountSourceRecord(
            id: source.id,
            revision: source.revision,
            kind: kind,
            harnessKey: source.harnessKey,
            label: source.label,
            priority: source.priority,
            enabled: source.enabled,
            baseUrl: source.baseUrl,
            secretRef: source.secretRef,
            upstreamIdentity: source.upstreamIdentity,
            refreshOwner: owner,
            homePath: source.homePath,
            generation: source.generation,
            accountId: source.accountId,
            accountStatus: source.accountStatus.map(lifecycleStatus),
            inCooldown: source.inCooldown,
            activePins: source.activePins,
            window5h: source.window5h.map(mapQuotaWindow),
            window7d: source.window7d.map(mapQuotaWindow),
            quotas: source.quotas.map(mapQuotaWindow)
        )
    }

    private func mapQuotaWindow(_ window: MobileQuotaWindow) -> QuotaWindowRecord {
        QuotaWindowRecord(
            id: window.id,
            accountKey: window.accountKey,
            windowKey: window.windowKey,
            usedFraction: window.usedFraction,
            resetsAtMs: window.resetsAtMs,
            measuredAtMs: window.measuredAtMs
        )
    }

    private func mobileAccountSourceInput(_ input: AccountSourceInput) -> MobileAccountSourceInput {
        let kind: MobileAccountSourceKind
        switch input.kind {
        case .local: kind = .local
        case .cliProxy: kind = .cliProxy
        case .custom: kind = .custom
        }
        let owner: MobileAccountRefreshOwner
        switch input.refreshOwner {
        case .localHarness: owner = .localHarness
        case .cliProxy: owner = .cliProxy
        case .none: owner = .none
        }
        return MobileAccountSourceInput(
            id: input.id,
            revision: input.revision,
            kind: kind,
            harnessKey: input.harnessKey,
            label: input.label,
            priority: input.priority,
            enabled: input.enabled,
            baseUrl: input.baseUrl,
            secretRef: input.secretRef,
            upstreamIdentity: input.upstreamIdentity,
            refreshOwner: owner,
            homePath: input.homePath,
            generation: input.generation
        )
    }

    private func mapModelApprovalPolicy(_ policy: MobileModelApprovalPolicy) -> ModelApprovalPolicyRecord {
        ModelApprovalPolicyRecord(
            roleKey: policy.roleKey,
            modelKey: policy.modelKey,
            requireOwnerApproval: policy.requireOwnerApproval,
            minRemainingQuotaPct: policy.minRemainingQuotaPct,
            policyRevision: policy.policyRevision
        )
    }

    private func mobileModelApprovalPolicy(_ policy: ModelApprovalPolicyRecord) -> MobileModelApprovalPolicy {
        MobileModelApprovalPolicy(
            roleKey: policy.roleKey,
            modelKey: policy.modelKey,
            requireOwnerApproval: policy.requireOwnerApproval,
            minRemainingQuotaPct: policy.minRemainingQuotaPct,
            policyRevision: policy.policyRevision
        )
    }

    private func mapApprovalDecision(_ decision: ApprovalDecision) -> MobileApprovalDecision {
        switch decision {
        case .allowOnce: .allowOnce
        case .allowScope: .allowScope
        case .deny: .deny
        }
    }

    private func mapDesignArtifactSource(_ source: MobileDesignArtifactSource) -> DesignArtifactSource {
        switch source {
        case .path(let path): .path(path)
        case .externalRef(let externalRef): .externalRef(externalRef)
        case .unknown: .unknown
        }
    }

    private func mapDesignArtifact(_ artifact: MobileDesignArtifact) -> DesignArtifactRecord {
        DesignArtifactRecord(
            id: artifact.id,
            revision: artifact.revision,
            planId: artifact.planId,
            nodeId: artifact.nodeId,
            source: mapDesignArtifactSource(artifact.source),
            contentDigest: artifact.contentDigest
        )
    }

    private func mapDesignGateState(_ state: MobileDesignGateState) -> DesignGateState {
        switch state {
        case .pending: .pending
        case .approved: .approved
        case .revise: .revise
        case .waived: .waived
        }
    }

    private func mapDesignGate(_ gate: MobileDesignGate) -> DesignGateRecord {
        DesignGateRecord(
            nodeId: gate.nodeId,
            missionId: gate.missionId,
            state: mapDesignGateState(gate.state),
            artifact: gate.artifact.map(mapDesignArtifact),
            decidedBy: gate.decidedBy,
            reason: gate.reason,
            decidedAtMs: gate.decidedAtMs,
            nodeStructuralRevision: gate.nodeStructuralRevision
        )
    }

    private func mapPlanAdoption(_ adoption: MobilePlanAdoption) -> PlanAdoptionRecord {
        PlanAdoptionRecord(
            agentId: adoption.agentId,
            nodeId: adoption.nodeId,
            adoptedAtSha: adoption.adoptedAtSha,
            dirtySnapshotId: adoption.dirtySnapshotId,
            adoptedAtMs: adoption.adoptedAtMs
        )
    }

    private func mapLaneInspection(_ inspection: MobileLaneInspection) -> LaneInspectionRecord {
        LaneInspectionRecord(
            nodeId: inspection.nodeId,
            missionId: inspection.missionId,
            untriagedCount: inspection.untriagedCount,
            blockingOpenCount: inspection.blockingOpenCount,
            reviewRounds: inspection.reviewRounds,
            verdict: inspection.verdict,
            reviewedSha: inspection.reviewedSha,
            adoption: inspection.adoption.map(mapPlanAdoption),
            nodeStructuralRevision: inspection.nodeStructuralRevision
        )
    }

    private func mapGranteeKind(_ kind: MobileThreadReadGranteeKind) -> ThreadReadGranteeKind {
        switch kind {
        case .principal: .principal
        case .agent: .agent
        }
    }

    private func mobileGranteeKind(_ kind: ThreadReadGranteeKind) -> MobileThreadReadGranteeKind {
        switch kind {
        case .principal: .principal
        case .agent: .agent
        }
    }

    private func mapThreadReadGrant(_ grant: MobileThreadReadGrant) -> ThreadReadGrantRecord {
        ThreadReadGrantRecord(
            id: grant.id,
            revision: grant.revision,
            threadId: grant.threadId,
            missionId: grant.missionId,
            granteeId: grant.granteeId,
            granteeKind: mapGranteeKind(grant.granteeKind),
            grantedBy: grant.grantedBy,
            createdAtMs: grant.createdAtMs,
            revokedAtMs: grant.revokedAtMs,
            revokedBy: grant.revokedBy
        )
    }

    private func mapDelegationEfficiency(_ value: MobileDelegationEfficiency) -> DelegationEfficiencyRecord {
        DelegationEfficiencyRecord(
            actualTotalTokens: value.actualTotalTokens,
            actualInputTokens: value.actualInputTokens,
            actualCachedTokens: value.actualCachedTokens,
            actualCostMicros: value.actualCostMicros,
            hasCostData: value.hasCostData,
            pricedSampleCount: value.pricedSampleCount,
            totalSampleCount: value.totalSampleCount,
            allSamplesPriced: value.allSamplesPriced,
            usagePagesComplete: value.usagePagesComplete,
            activeAgentCount: value.activeAgentCount,
            estimatedSingleThreadTokens: value.estimatedSingleThreadTokens,
            estimatedSingleThreadCostMicros: value.estimatedSingleThreadCostMicros,
            inputTokenSavingsPct: value.inputTokenSavingsPct,
            plannedLaneCount: value.plannedLaneCount,
            plannedReviewedCount: value.plannedReviewedCount,
            plannedFirstPassCount: value.plannedFirstPassCount,
            plannedFirstPassPct: value.plannedFirstPassPct,
            plannedAvgRoundsTenths: value.plannedAvgRoundsTenths,
            adhocLaneCount: value.adhocLaneCount,
            adhocReviewedCount: value.adhocReviewedCount,
            adhocFirstPassCount: value.adhocFirstPassCount,
            adhocFirstPassPct: value.adhocFirstPassPct,
            adhocAvgRoundsTenths: value.adhocAvgRoundsTenths,
            resolvedSpecDecisions: value.resolvedSpecDecisions,
            openSpecDecisions: value.openSpecDecisions,
            precodeSpecCatches: value.precodeSpecCatches,
            deltaReviewSaves: value.deltaReviewSaves,
            fileLockCollisions: value.fileLockCollisions
        )
    }

    private func mapMissionRoi(_ value: MobileMissionRoiSummary) -> MissionRoiSummaryRecord {
        MissionRoiSummaryRecord(
            missionId: value.missionId,
            observedCostMicros: value.observedCostMicros,
            coordinatorCostMicros: value.coordinatorCostMicros,
            routingSavingsMicros: value.routingSavingsMicros,
            contextCounterfactualLowMicros: value.contextCounterfactualLowMicros,
            contextCounterfactualMidMicros: value.contextCounterfactualMidMicros,
            contextCounterfactualHighMicros: value.contextCounterfactualHighMicros,
            compactionsObserved: value.compactionsObserved,
            compactionsAvoided200k: value.compactionsAvoided200k,
            specCatches: value.specCatches,
            specSpendMicros: value.specSpendMicros,
            repoMedianFixRoundMicros: value.repoMedianFixRoundMicros,
            repoFixRoundSampleCount: value.repoFixRoundSampleCount,
            pairedDeltaReviewSavingsPct: value.pairedDeltaReviewSavingsPct,
            fileLockConflictsPrevented: value.fileLockConflictsPrevented,
            pairedCostMicros: value.pairedCostMicros
        )
    }

    private func mapDocKind(_ kind: MobileDocKind) -> DocKind {
        switch kind {
        case .overview: .overview
        case .domain: .domain
        case .invariant: .invariant
        case .decision: .decision
        case .runbook: .runbook
        case .external: .external
        }
    }

    private func mobileDocKind(_ kind: DocKind) -> MobileDocKind {
        switch kind {
        case .overview: .overview
        case .domain: .domain
        case .invariant: .invariant
        case .decision: .decision
        case .runbook: .runbook
        case .external: .external
        }
    }

    private func mapDocMeta(_ meta: MobileDocMeta) -> DocMetaRecord {
        DocMetaRecord(
            id: meta.id,
            kind: mapDocKind(meta.kind),
            title: meta.title,
            summary: meta.summary,
            ownsPaths: meta.ownsPaths,
            tags: meta.tags,
            lastVerifiedCommit: meta.lastVerifiedCommit,
            stale: meta.stale,
            staleFiles: meta.staleFiles,
            tokenEstimate: meta.tokenEstimate,
            revision: meta.revision,
            relPath: meta.relPath
        )
    }

    private func mapDocSectionHit(_ hit: MobileDocSectionHit) -> DocSectionHitRecord {
        DocSectionHitRecord(
            docId: hit.docId,
            relPath: hit.relPath,
            heading: hit.heading,
            snippet: hit.snippet,
            score: hit.score,
            sectionSlug: hit.sectionSlug,
            tokenEstimate: hit.tokenEstimate
        )
    }

    private func mapDocReadResult(_ result: MobileDocReadResult) -> DocReadResultRecord {
        let content: DocContent
        switch result.content {
        case .body(let markdown):
            content = .body(markdown)
        case .toc(let entries):
            content = .toc(entries.map { DocTocEntryRecord(heading: $0.heading, level: $0.level, tokenEstimate: $0.tokenEstimate) })
        }
        return DocReadResultRecord(meta: mapDocMeta(result.meta), content: content)
    }

    private func mapUpdatePhase(_ phase: MobileUpdatePhase) -> UpdatePhase {
        switch phase {
        case .idle: .idle
        case .checking: .checking
        case .available: .available
        case .staging: .staging
        case .staged: .staged
        case .draining: .draining
        case .applying: .applying
        case .rolledBack: .rolledBack
        case .failed: .failed
        }
    }

    private func mapUpdateApplyTarget(_ target: MobileUpdateApplyTarget) -> UpdateApplyTarget {
        switch target {
        case .desktopOnly: .desktopOnly
        case .daemon: .daemon
        }
    }

    private func mobileUpdateApplyTarget(_ target: UpdateApplyTarget) -> MobileUpdateApplyTarget {
        switch target {
        case .desktopOnly: .desktopOnly
        case .daemon: .daemon
        }
    }

    private func mobileUpdateDrainMode(_ mode: UpdateDrainMode) -> MobileUpdateDrainMode {
        switch mode {
        case .waitActiveTurns: .waitActiveTurns
        case .hibernateNow: .hibernateNow
        }
    }

    private func mapUpdateChannel(_ channel: MobileUpdateChannel) -> UpdateChannel {
        switch channel {
        case .stable: .stable
        case .beta: .beta
        }
    }

    private func mobileUpdateChannel(_ channel: UpdateChannel) -> MobileUpdateChannel {
        switch channel {
        case .stable: .stable
        case .beta: .beta
        }
    }

    private func mapUpdatePolicy(_ policy: MobileUpdatePolicy) -> UpdatePolicyRecord {
        UpdatePolicyRecord(
            autoCheck: policy.autoCheck,
            autoStage: policy.autoStage,
            channel: mapUpdateChannel(policy.channel),
            drainGraceSecs: policy.drainGraceSecs,
            manifestUrl: policy.manifestUrl
        )
    }

    private func mobileUpdatePolicy(_ policy: UpdatePolicyRecord) -> MobileUpdatePolicy {
        MobileUpdatePolicy(
            autoCheck: policy.autoCheck,
            autoStage: policy.autoStage,
            channel: mobileUpdateChannel(policy.channel),
            drainGraceSecs: policy.drainGraceSecs,
            manifestUrl: policy.manifestUrl
        )
    }

    private func mapUpdateCandidate(_ candidate: MobileUpdateCandidate) -> UpdateCandidateRecord {
        UpdateCandidateRecord(
            version: candidate.version,
            sourceSha: candidate.sourceSha,
            minSchemaVersion: candidate.minSchemaVersion,
            target: candidate.target,
            sha256: candidate.sha256,
            sizeBytes: candidate.sizeBytes,
            changelog: candidate.changelog,
            url: candidate.url
        )
    }

    private func mapUpdateStatus(_ status: MobileUpdateStatus) -> UpdateStatusRecord {
        UpdateStatusRecord(
            currentVersion: status.currentVersion,
            currentSourceSha: status.currentSourceSha,
            phase: mapUpdatePhase(status.phase),
            policy: status.policy.map(mapUpdatePolicy),
            available: status.available.map(mapUpdateCandidate),
            staged: status.staged.map(mapUpdateCandidate),
            progress: status.progress.map { UpdateProgressRecord(downloadedBytes: $0.downloadedBytes, totalBytes: $0.totalBytes) },
            lastError: status.lastError,
            lastCheckedAtMs: status.lastCheckedAtMs,
            activeUpdateId: status.activeUpdateId,
            pendingTarget: status.pendingTarget.map(mapUpdateApplyTarget)
        )
    }

    private func mapOutbox(_ entry: MobileOutboxEntry) -> PendingOutboxItem {
        PendingOutboxItem(
            clientRequestId: entry.clientRequestId,
            threadId: entry.threadId,
            body: entry.body,
            createdAtLabel: String(entry.createdAtMs),
            environmentId: entry.environmentId,
            deviceId: entry.deviceId,
            refusedCode: entry.refusedCode,
            sendError: entry.sendError
        )
    }

    private func mapRouteMode(_ mode: MobileRouteMode) -> RouteMode {
        switch mode {
        case .direct: .direct
        case .coordination: .coordination
        case .directPublic: .directPublic
        }
    }

    private func mobileRouteMode(_ mode: RouteMode) -> MobileRouteMode {
        switch mode {
        case .direct: .direct
        case .coordination: .coordination
        case .directPublic: .directPublic
        }
    }

    private func mapRouteKind(_ kind: MobileRouteKind) -> RouteKind {
        switch kind {
        case .directTls: .directTls
        case .meshNoise: .meshNoise
        case .coord: .coord
        }
    }

    private func mapHostStatus(_ status: MobileHostStatus) -> HostStatus {
        switch status {
        case .ready: .ready
        case .reconfirmRequired: .reconfirmRequired
        }
    }

    private func mapHostModes(_ modes: MobileHostModes) -> HostModesRecord {
        HostModesRecord(
            directEndpoint: modes.directEndpoint,
            coordinationUrl: modes.coordinationUrl,
            publicEndpoint: modes.publicEndpoint,
            publicAllowedCidrs: modes.publicAllowedCidrs,
            publicAllowsAnyAddress: modes.publicAllowsAnyAddress,
            order: modes.order.map(mapRouteMode),
            hops: modes.hops.map { RouteHopRecord(kind: mapRouteKind($0.kind), endpoint: $0.endpoint) }
        )
    }

    private func mapHost(_ host: MobileHost) -> PairedHostRecord {
        PairedHostRecord(
            envId: host.envId,
            address: host.address,
            deviceId: host.deviceId,
            deviceFingerprint: host.deviceFingerprint,
            originFingerprint: host.originFingerprint,
            spkiFingerprint: host.spkiFingerprint,
            scopes: host.scopes,
            pairedAtMs: host.pairedAtMs,
            status: mapHostStatus(host.status),
            modes: mapHostModes(host.modes),
            retiredIntentCount: host.retiredIntentCount ?? 0,
            retiredIntentsUnreadable: host.retiredIntentCount == nil
        )
    }

    private func mapPendingPairing(_ pending: MobilePendingPairing) -> PendingPairingRecord {
        PendingPairingRecord(
            pendingId: pending.pendingId,
            envId: pending.envId,
            address: pending.address,
            deviceId: pending.deviceId,
            deviceFingerprint: pending.deviceFingerprint,
            originFingerprint: pending.originFingerprint,
            spkiFingerprint: pending.spkiFingerprint,
            grantedScopes: pending.grantedScopes,
            offerExpiresAtMs: pending.offerExpiresAtMs,
            confirmByMs: pending.confirmByMs,
            originKeyChanged: pending.originKeyChanged,
            replacesExisting: pending.replacesExisting
        )
    }

    public func fetchMissions() async -> [MissionRow] {
        guard let snapshot = currentSnapshot() else { return [] }
        return snapshot.missions.map { mapMission($0, snapshot: snapshot) }
    }

    public func fetchThreadMessages(threadId: String) async -> [ThreadMessage] {
        guard let session else { return [] }
        return session.threadTranscript(threadId: threadId, maxItems: 200).map(mapTranscriptItem)
    }

    public func fetchTreeNodes(missionId: String) async -> [TreeNodeRow] {
        guard let snapshot = currentSnapshot() else { return [] }
        return snapshot.agents.filter { $0.missionId == missionId }.map { agent in
            TreeNodeRow(
                id: agent.id,
                parentId: agent.parentId,
                missionId: missionId,
                title: agent.title,
                roleLabel: agent.roleKey,
                depth: Int(agent.depth),
                state: agentState(agent.state),
                overlay: overlay(agent.overlay),
                foldedCount: Int(min(agent.childCount, UInt64(Int.max))),
                hasBlockingDescendant: agent.state == .needsYou,
                threadId: agent.threadId,
                planNodeId: agent.planNodeId
            )
        }
    }

    public func fetchNeedsYou() async -> [NeedsYouItem] {
        guard let snapshot = currentSnapshot() else { return [] }
        return snapshot.needsYou.filter { !$0.resolved }.map { mapNeedsYou($0, environmentId: snapshot.environmentId) }
    }

    public func fetchMachines() async -> [SovereignMachine] {
        guard let snapshot = currentSnapshot() else { return [] }
        return snapshot.environments.map { row in
            SovereignMachine(
                id: row.id,
                name: row.name,
                transport: .lan,
                latencyMs: Int(row.latencyMs ?? 0),
                lastContact: row.lastContactMs.map(String.init) ?? String(localized: "unknown"),
                loadSummary: String(localized: "Active roots \(Int(min(row.activeRoots, UInt64(Int.max))))"),
                activeRoots: Int(min(row.activeRoots, UInt64(Int.max))),
                staleInterval: row.staleSinceMs == nil ? String(localized: "fresh") : String(localized: "stale"),
                isConnected: snapshot.connection != .closed,
                isCurrent: row.id == snapshot.environmentId
            )
        }
    }

    public func fetchCapabilities() async -> [HarnessCapabilityRow] {
        currentSnapshot()?.harnesses.map { mapHarness($0) } ?? []
    }

    public func fetchAccounts() async -> [AccountRecord] {
        guard let snapshot = currentSnapshot() else { return [] }
        return snapshot.accounts.map(mapAccount)
    }

    private static let defaultEffortLabel = "default"

    private func mapExecutionMode(_ mode: MobileRouteExecutionMode) -> RouteExecutionMode {
        switch mode {
        case .localExecution: .localExecution
        case .remoteInference: .remoteInference
        }
    }

    private func mobileExecutionMode(_ mode: RouteExecutionMode) -> MobileRouteExecutionMode {
        switch mode {
        case .localExecution: .localExecution
        case .remoteInference: .remoteInference
        }
    }

    private func mapFallbackPolicy(_ policy: MobileFallbackPolicy, harnesses: [MobileHarnessRow]) -> FallbackPolicy {
        let failback: FailbackPolicy
        switch policy.failback {
        case .newAgentsImmediately: failback = .newAgentsImmediately
        case .nextTurn: failback = .nextTurn
        case .manual: failback = .manual
        }
        let scopeLabel = policy.scopeValue.isEmpty ? policy.scopeKind : policy.scopeValue
        return FallbackPolicy(
            scopeLabel: scopeLabel,
            revision: policy.revision,
            entries: policy.entries.map { entry in
                FallbackEntry(
                    id: "\(entry.ordinal)",
                    harnessId: entry.harnessKey,
                    harnessDisplay: harnesses.first(where: { $0.harnessKey == entry.harnessKey })?.displayName ?? entry.harnessKey,
                    model: entry.modelKey,
                    effort: entry.effortKey ?? Self.defaultEffortLabel,
                    poolLabel: entry.poolKey,
                    eligible: true,
                    skippedReason: nil,
                    executionMode: mapExecutionMode(entry.executionMode),
                    environmentId: entry.environmentId
                )
            },
            onMacroQuota: policy.onMacroQuota,
            onProviderOutageAfterSecs: policy.onProviderOutageAfterSecs.map { UInt32(min($0, UInt64(UInt32.max))) },
            onModelError: policy.onModelError,
            onOfflineUseLocal: policy.onOfflineUseLocal,
            failbackPolicy: failback,
            id: policy.id,
            scopeKind: policy.scopeKind,
            scopeValue: policy.scopeValue,
            primaryEnvironmentId: policy.primaryEnvironmentId,
            primaryHarnessKey: policy.primaryHarnessKey,
            primaryModelKey: policy.primaryModelKey,
            primaryPoolKey: policy.primaryPoolKey,
            primaryEffortKey: policy.primaryEffortKey,
            primaryExecutionMode: mapExecutionMode(policy.primaryExecutionMode)
        )
    }

    public func fetchFallbackPolicy() async -> FallbackPolicy {
        let confirmed = withStateLock { lastConfirmedFallbackPolicy }
        guard let snapshot = currentSnapshot(), let policy = snapshot.fallbackPolicies.first else {
            if let confirmed {
                return confirmed
            }
            return FallbackPolicy(
                scopeLabel: String(localized: "Role · Coordinator"),
                revision: 1,
                entries: [],
                onMacroQuota: false,
                onProviderOutageAfterSecs: nil,
                onModelError: false,
                onOfflineUseLocal: false,
                failbackPolicy: .newAgentsImmediately
            )
        }
        let projected = mapFallbackPolicy(policy, harnesses: snapshot.harnesses)
        if let confirmed, confirmed.id == projected.id, confirmed.revision > projected.revision {
            return confirmed
        }
        return projected
    }

    public func fetchRecoveryBatch() async -> RecoveryBatch? {
        guard let batch = currentSnapshot()?.recoveryBanner else { return nil }
        return RecoveryBatch(
            recoveryId: batch.recoveryId,
            revision: batch.revision,
            createdAtMs: batch.createdAtMs,
            totalLeads: UInt32(min(batch.totalLeads, UInt64(UInt32.max))),
            unresolvedCount: UInt32(min(batch.unresolvedCount, UInt64(UInt32.max)))
        )
    }

    public func listRecoveryLeads(recoveryId: String, pageToken: String?) async -> RecoveryLeadPage {
        guard let session else {
            return RecoveryLeadPage(leads: [], pageInfo: PageInfo(nextPageToken: nil, hasMore: false))
        }
        return perform {
            let page = try session.listRecoveryLeadsPage(
                recoveryId: recoveryId,
                pageSize: 200,
                pageToken: pageToken ?? ""
            )
            let nextToken = page.hasMore && !page.nextPageToken.isEmpty ? page.nextPageToken : nil
            return RecoveryLeadPage(
                leads: page.leads.map { row in
                    RecoveryLeadEntry(
                        leadId: row.leadId,
                        title: row.leadId,
                        missionName: "",
                        unresolved: row.unresolved,
                        eligible: row.unresolved,
                        lastOutcome: row.lastOutcome.map { outcome in
                            RecoveryLeadOutcome(
                                leadId: outcome.leadId,
                                status: recoveryOutcomeStatus(outcome.status),
                                errorClass: outcome.errorClass,
                                detail: outcome.detail
                            )
                        }
                    )
                },
                pageInfo: PageInfo(nextPageToken: nextToken, hasMore: nextToken != nil)
            )
        } ?? RecoveryLeadPage(leads: [], pageInfo: PageInfo(nextPageToken: nil, hasMore: false))
    }

    private func recoveryOutcomeStatus(_ status: MobileRecoveryOutcomeStatus) -> RecoveryOutcomeStatus {
        switch status {
        case .resumed: .resumed
        case .stillPaused: .stillPaused
        case .failedRetryable: .failedRetryable
        case .skipped: .skipped
        }
    }

    private func mapResumeAll(_ result: MobileResumeAllResult) -> ResumeAllResponse {
        ResumeAllResponse(
            recoveryId: result.recoveryId,
            outcomes: result.outcomes.map { outcome in
                RecoveryLeadOutcome(
                    leadId: outcome.leadId,
                    status: recoveryOutcomeStatus(outcome.status),
                    errorClass: outcome.errorClass,
                    detail: outcome.detail
                )
            },
            pageInfo: PageInfo(nextPageToken: result.hasMore ? result.nextPageToken : nil, hasMore: result.hasMore),
            remainingUnresolved: UInt32(min(result.remainingUnresolved, UInt64(UInt32.max)))
        )
    }

    public func resumeAll(recoveryId: String, leadIds: [String], idempotencyKey: String) async -> ResumeAllResponse {
        guard let session else {
            return ResumeAllResponse(
                recoveryId: recoveryId,
                outcomes: [],
                pageInfo: PageInfo(nextPageToken: nil, hasMore: false),
                remainingUnresolved: 0
            )
        }
        let result = perform {
            try session.resumeAllWithKey(recoveryId: recoveryId, leadIds: leadIds, idempotencyKey: idempotencyKey)
        }
        if result != nil {
            invalidateSnapshot()
        }
        if let result {
            return mapResumeAll(result)
        }
        return ResumeAllResponse(
            recoveryId: recoveryId,
            outcomes: [],
            pageInfo: PageInfo(nextPageToken: nil, hasMore: false),
            remainingUnresolved: 0
        )
    }

    public func listRecoveryOutcomes(recoveryId: String, idempotencyKey: String, pageToken: String?) async -> ResumeAllResponse {
        guard let session else {
            return ResumeAllResponse(
                recoveryId: recoveryId,
                outcomes: [],
                pageInfo: PageInfo(nextPageToken: nil, hasMore: false),
                remainingUnresolved: 0
            )
        }
        let result = perform {
            try session.listRecoveryOutcomes(
                recoveryId: recoveryId,
                idempotencyKey: idempotencyKey,
                pageSize: 200,
                pageToken: pageToken ?? ""
            )
        }
        if let result {
            return mapResumeAll(result)
        }
        return ResumeAllResponse(
            recoveryId: recoveryId,
            outcomes: [],
            pageInfo: PageInfo(nextPageToken: nil, hasMore: false),
            remainingUnresolved: 0
        )
    }

    public func setAccountStatus(_ request: SetAccountStatusRequest) async -> AccountRecord? {
        guard let session else { return nil }
        let receipt = perform {
            try session.setAccountStatus(
                harnessId: request.harnessId,
                accountId: request.accountId,
                status: mobileLifecycleStatus(request.status),
                drainPolicy: drainPolicy(request.drainPolicy)
            )
        }
        guard let receipt, accepted(receipt) else { return nil }
        return currentSnapshot()?.accounts.first { $0.id == request.accountId }.map(mapAccount)
    }

    public func setFallbackPolicy(_ policy: FallbackPolicy) async throws -> FallbackPolicy {
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: Self.sessionUnavailableMessage)
        }
        let failback: MobileFailbackPolicy
        switch policy.failbackPolicy {
        case .newAgentsImmediately: failback = .newAgentsImmediately
        case .nextTurn: failback = .nextTurn
        case .manual: failback = .manual
        }
        let mobilePolicy = MobileFallbackPolicy(
            id: policy.id,
            revision: policy.revision,
            scopeKind: policy.scopeKind,
            scopeValue: policy.scopeValue,
            primaryEnvironmentId: policy.primaryEnvironmentId,
            primaryHarnessKey: policy.primaryHarnessKey,
            primaryModelKey: policy.primaryModelKey,
            primaryPoolKey: policy.primaryPoolKey,
            primaryEffortKey: policy.primaryEffortKey,
            primaryExecutionMode: mobileExecutionMode(policy.primaryExecutionMode),
            entries: policy.entries.enumerated().map { index, entry in
                MobileFallbackEntry(
                    ordinal: UInt64(index),
                    environmentId: entry.environmentId,
                    harnessKey: entry.harnessId,
                    modelKey: entry.model,
                    poolKey: entry.poolLabel,
                    effortKey: entry.effort == Self.defaultEffortLabel ? nil : entry.effort,
                    executionMode: mobileExecutionMode(entry.executionMode)
                )
            },
            onMacroQuota: policy.onMacroQuota,
            onProviderOutageAfterSecs: policy.onProviderOutageAfterSecs.map(UInt64.init),
            onModelError: policy.onModelError,
            onOfflineUseLocal: policy.onOfflineUseLocal,
            failback: failback
        )
        let receipt: MobileReceipt
        do {
            receipt = try session.setFallbackPolicy(policy: mobilePolicy)
            clearError()
        } catch {
            record(error)
            throw error
        }
        guard receipt.phase == .accepted || receipt.phase == .completed else {
            let mapped = mapReceipt(receipt)
            recordMessage(mapped.failureMessage)
            throw AkortBridgeError.rejected(message: mapped.failureMessage)
        }
        invalidateSnapshot()
        let expectedRevision = max(policy.revision + 1, receipt.revision)
        let confirmed: FallbackPolicy
        if let snapshot = currentSnapshot(),
           let saved = snapshot.fallbackPolicies.first(where: { $0.id == policy.id }),
           saved.revision >= expectedRevision {
            confirmed = mapFallbackPolicy(saved, harnesses: snapshot.harnesses)
        } else {
            confirmed = policy.withRevision(expectedRevision)
        }
        withStateLock { lastConfirmedFallbackPolicy = confirmed }
        return confirmed
    }

    public func refreshAccountSources() async -> [AccountSourceRecord] {
        guard let session else { return [] }
        let page = perform {
            try session.refreshAccountSources(pageToken: nil)
        }
        invalidateSnapshot()
        return page?.rows.map(mapAccountSource) ?? []
    }

    public func addAccountSource(_ input: AccountSourceInput) async -> AccountSourceRecord? {
        guard let session else { return nil }
        let receipt = perform {
            try session.addAccountSource(input: mobileAccountSourceInput(input))
        }
        guard let receipt, accepted(receipt) else { return nil }
        let rows = await refreshAccountSources()
        return rows.first { $0.id == receipt.resultId || $0.id == input.id }
    }

    public func updateAccountSource(_ input: AccountSourceInput) async -> AccountSourceRecord? {
        guard let session else { return nil }
        let receipt = perform {
            try session.updateAccountSource(input: mobileAccountSourceInput(input))
        }
        guard let receipt, accepted(receipt) else { return nil }
        let rows = await refreshAccountSources()
        return rows.first { $0.id == receipt.resultId || $0.id == input.id }
    }

    public func setAccountSourceEnabled(sourceId: String, enabled: Bool) async -> AccountSourceRecord? {
        guard let session else { return nil }
        let receipt = perform {
            try session.setAccountSourceEnabled(sourceId: sourceId, enabled: enabled)
        }
        guard let receipt, accepted(receipt) else { return nil }
        let rows = await refreshAccountSources()
        return rows.first { $0.id == sourceId }
    }

    public func removeAccountSource(sourceId: String) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.removeAccountSource(sourceId: sourceId)
        }
        return accepted(receipt)
    }

    public func reorderAccountSources(harnessKey: String, sourceIds: [String]) async -> [AccountSourceRecord] {
        guard let session else { return [] }
        _ = perform {
            try session.reorderAccountSources(harnessKey: harnessKey, sourceIds: sourceIds)
        }
        return await refreshAccountSources()
    }

    public func fetchModelApprovalPolicies() async -> [ModelApprovalPolicyRecord] {
        guard let snapshot = currentSnapshot() else { return [] }
        return snapshot.modelApprovalPolicies.map(mapModelApprovalPolicy)
    }

    public func approveModel(requestId: String, binding: ModelApprovalBindingRecord) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.approveModel(requestId: requestId, binding: mobileModelApprovalBinding(binding))
        }
        return accepted(receipt)
    }

    public func denyModel(requestId: String) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.denyModel(requestId: requestId)
        }
        return accepted(receipt)
    }

    public func fetchModelApprovalPolicy(roleKey: String, modelKey: String) async -> ModelApprovalPolicyRecord? {
        guard let session else { return nil }
        let policy = perform {
            try session.getModelApprovalPolicy(roleKey: roleKey, modelKey: modelKey)
        }
        return policy.map(mapModelApprovalPolicy)
    }

    public func saveModelApprovalPolicy(_ policy: ModelApprovalPolicyRecord) async -> ModelApprovalPolicyRecord? {
        guard let session else { return nil }
        let receipt = perform {
            try session.setModelApprovalPolicy(policy: mobileModelApprovalPolicy(policy))
        }
        guard let receipt, accepted(receipt) else { return nil }
        return await fetchModelApprovalPolicy(roleKey: policy.roleKey, modelKey: policy.modelKey) ?? policy
    }

    public func answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.answerBrowserOriginApproval(requestId: requestId, decision: mapApprovalDecision(decision))
        }
        return accepted(receipt)
    }

    public func refreshTabBindings() async -> [BrowserTabBindingRecord] {
        guard let session else { return [] }
        let page = perform {
            try session.refreshTabBindings(pageToken: nil)
        }
        invalidateSnapshot()
        return page?.rows.map(mapBrowserTabBinding) ?? []
    }

    public func fetchArtifact(artifactId: String, expectedSha256: String, maxBytes: UInt64) async throws -> ArtifactBytesResult {
        guard maxBytes > 0, maxBytes <= maxMobileArtifactBytes else {
            throw AkortBridgeError.invalidArgument(message: "maxBytes must be between 1 and \(maxMobileArtifactBytes)")
        }
        guard let session else {
            throw AkortBridgeError.bridgeFailure(message: "session unavailable")
        }
        do {
            let result = try session.fetchArtifact(artifactId: artifactId, expectedSha256: expectedSha256, maxBytes: maxBytes)
            clearError()
            return ArtifactBytesResult(
                artifactId: result.artifactId,
                sha256: result.sha256,
                totalBytes: result.totalBytes,
                bytes: result.bytes
            )
        } catch {
            record(error)
            throw error
        }
    }

    public func latestHandoff(threadId: String) -> HandoffNoticeRecord? {
        session?.latestHandoff(threadId: threadId).map(mapHandoffNotice)
    }

    public func switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.setAgentRoute(
                agentId: agentId,
                target: mobileRouteTarget(target),
                applyTiming: mobileApplyTiming(applyTiming),
                contextPolicy: mobileContextPolicy(contextPolicy)
            )
        }
        return accepted(receipt)
    }

    public func restartAgent(agentId: String, contextPolicy: ContextPolicy) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.restartAgent(agentId: agentId, contextPolicy: mobileContextPolicy(contextPolicy))
        }
        return accepted(receipt)
    }

    public func failbackAgent(agentId: String, pinGeneration: UInt64) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.failbackAgent(agentId: agentId, pinGeneration: pinGeneration)
        }
        return accepted(receipt)
    }

    public func handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: UInt64) async -> Bool {
        guard let session else { return false }
        let mobileCheckpoint = checkpoint.map { MobileRef(kind: $0.kind, id: $0.id, revision: $0.revision) }
        let receipt = perform {
            try session.handoffMission(
                missionId: missionId,
                destinationEnvironmentId: destinationEnvironmentId,
                checkpoint: mobileCheckpoint,
                handoffFence: handoffFence
            )
        }
        return accepted(receipt)
    }

    public func fetchDesignGates() async -> [DesignGateRecord] {
        guard let snapshot = currentSnapshot() else { return [] }
        return snapshot.designGates.map(mapDesignGate)
    }

    public func fetchDesignArtifacts() async -> [DesignArtifactRecord] {
        guard let snapshot = currentSnapshot() else { return [] }
        return snapshot.designArtifacts.map(mapDesignArtifact)
    }

    public func refreshDesignGate(nodeId: String) async -> DesignGateRecord? {
        guard let session else { return nil }
        let gate = perform {
            try session.refreshDesignGate(nodeId: nodeId)
        }
        return gate.map(mapDesignGate)
    }

    public func approveDesign(nodeId: String, reviewedStructuralRevision: UInt64, artifactRevision: UInt64, contentDigest: String) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.approveDesign(
                nodeId: nodeId,
                reviewedStructuralRevision: reviewedStructuralRevision,
                artifactRevision: artifactRevision,
                contentDigest: contentDigest
            )
        }
        return accepted(receipt)
    }

    public func reviseDesign(nodeId: String, reviewedStructuralRevision: UInt64, artifactRevision: UInt64, feedback: String) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.reviseDesign(
                nodeId: nodeId,
                reviewedStructuralRevision: reviewedStructuralRevision,
                artifactRevision: artifactRevision,
                feedback: feedback
            )
        }
        return accepted(receipt)
    }

    public func waiveDesignGate(nodeId: String, reviewedStructuralRevision: UInt64, reason: String) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.waiveDesignGate(nodeId: nodeId, reviewedStructuralRevision: reviewedStructuralRevision, reason: reason)
        }
        return accepted(receipt)
    }

    public func fetchPlanAdoptions() async -> [PlanAdoptionRecord] {
        guard let snapshot = currentSnapshot() else { return [] }
        return snapshot.planAdoptions.map(mapPlanAdoption)
    }

    public func adoptAgent(nodeId: String, agentId: String) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.adoptAgent(nodeId: nodeId, agentId: agentId)
        }
        return accepted(receipt)
    }

    public func inspectLane(nodeId: String) async -> LaneInspectionRecord? {
        guard let session else { return nil }
        let inspection = perform {
            try session.inspectLane(nodeId: nodeId)
        }
        return inspection.map(mapLaneInspection)
    }

    public func refreshThreadReadGrants() async -> [ThreadReadGrantRecord] {
        guard let session else { return [] }
        let page = perform {
            try session.refreshThreadReadGrants(pageToken: nil)
        }
        invalidateSnapshot()
        return page?.rows.map(mapThreadReadGrant) ?? []
    }

    public func createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.createThreadReadGrant(
                threadId: threadId,
                granteeId: granteeId,
                granteeKind: mobileGranteeKind(granteeKind)
            )
        }
        return accepted(receipt)
    }

    public func revokeThreadReadGrant(grantId: String) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.revokeThreadReadGrant(grantId: grantId)
        }
        return accepted(receipt)
    }

    public func fetchDelegationEfficiency() async -> DelegationEfficiencyRecord? {
        guard let snapshot = currentSnapshot() else { return nil }
        return mapDelegationEfficiency(snapshot.delegationEfficiency)
    }

    public func fetchMissionRoiSummaries() async -> [MissionRoiSummaryRecord] {
        guard let snapshot = currentSnapshot() else { return [] }
        return snapshot.missionRoiSummaries.map(mapMissionRoi)
    }

    public func refreshMissionRoi(missionId: String) async -> MissionRoiSummaryRecord? {
        guard let session else { return nil }
        let summary = perform {
            try session.refreshMissionRoi(missionId: missionId)
        }
        return summary.map(mapMissionRoi)
    }

    public func refreshDocs(projectId: String, kind: DocKind?) async -> [DocMetaRecord] {
        guard let session else { return [] }
        let page = perform {
            try session.listDocs(projectId: projectId, kind: kind.map(mobileDocKind), pageSize: 100, pageToken: "")
        }
        return page?.rows.map(mapDocMeta) ?? []
    }

    public func searchDocs(projectId: String, query: String, kind: DocKind?) async -> [DocSectionHitRecord] {
        guard let session else { return [] }
        let page = perform {
            try session.searchDocs(projectId: projectId, query: query, kind: kind.map(mobileDocKind), pageSize: 100, pageToken: "")
        }
        return page?.rows.map(mapDocSectionHit) ?? []
    }

    public func readDoc(projectId: String, docId: String, tocOnly: Bool, section: String?) async -> DocReadResultRecord? {
        guard let session else { return nil }
        let result = perform {
            try session.readDoc(projectId: projectId, docId: docId, tocOnly: tocOnly, section: section)
        }
        return result.map(mapDocReadResult)
    }

    public func refreshStaleDocs(projectId: String) async -> [DocMetaRecord] {
        guard let session else { return [] }
        let page = perform {
            try session.listStaleDocs(projectId: projectId, pageSize: 100, pageToken: "")
        }
        return page?.rows.map(mapDocMeta) ?? []
    }

    public func docsForFiles(projectId: String, paths: [String]) async -> DocsForFilesResultRecord {
        guard let session else { return DocsForFilesResultRecord(rows: [], truncated: false) }
        guard let result = perform({
            try session.docsForFiles(projectId: projectId, paths: paths)
        }) else {
            return DocsForFilesResultRecord(rows: [], truncated: false)
        }
        return DocsForFilesResultRecord(rows: result.rows.map(mapDocMeta), truncated: result.truncated)
    }

    public func markDocVerified(projectId: String, docId: String, commit: String) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.markDocVerified(projectId: projectId, docId: docId, commit: commit)
        }
        return accepted(receipt)
    }

    public func upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: UInt64) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.upsertDoc(projectId: projectId, relPath: relPath, markdown: markdown, expectedRevision: expectedRevision)
        }
        return accepted(receipt)
    }

    public func rebuildDocsIndex(projectId: String) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.rebuildDocsIndex(projectId: projectId)
        }
        return accepted(receipt)
    }

    public func refreshUpdateStatus() async -> UpdateStatusRecord? {
        guard let session else { return nil }
        let status = perform {
            try session.refreshUpdateStatus()
        }
        return status.map(mapUpdateStatus)
    }

    public func checkForUpdate(manifestUrl: String?) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.checkForUpdate(manifestUrl: manifestUrl)
        }
        return accepted(receipt)
    }

    public func stageUpdate(version: String) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.stageUpdate(version: version)
        }
        return accepted(receipt)
    }

    public func applyUpdate(version: String, target: UpdateApplyTarget?, drainMode: UpdateDrainMode?, graceSecs: UInt32?) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.applyUpdate(
                version: version,
                applyTarget: target.map(mobileUpdateApplyTarget),
                drainMode: drainMode.map(mobileUpdateDrainMode),
                graceSecs: graceSecs
            )
        }
        return accepted(receipt)
    }

    public func cancelUpdate(version: String?) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.cancelUpdate(version: version)
        }
        return accepted(receipt)
    }

    public func saveUpdatePolicy(_ policy: UpdatePolicyRecord) async -> Bool {
        guard let session else { return false }
        let receipt = perform {
            try session.setUpdatePolicy(policy: mobileUpdatePolicy(policy))
        }
        return accepted(receipt)
    }

    public func cancelOutboxEntry(clientRequestId: String) async -> Bool {
        guard let session else { return false }
        let cancelled = perform {
            try session.cancelOutboxEntry(clientRequestId: clientRequestId)
        } ?? false
        invalidateSnapshot()
        return cancelled
    }

    public func editOutboxEntry(clientRequestId: String, newBody: String) async -> PendingOutboxItem? {
        guard let session else { return nil }
        let entry = perform {
            try session.editOutboxEntry(clientRequestId: clientRequestId, newBody: newBody)
        }
        invalidateSnapshot()
        return entry.map(mapOutbox)
    }

    public func flushOutbox() async -> [PendingOutboxItem] {
        guard let session else { return [] }
        _ = perform {
            try session.flushOutbox()
        }
        invalidateSnapshot()
        return currentSnapshot()?.outbox.map(mapOutbox) ?? []
    }

    public func listPairedHosts() async -> [PairedHostRecord] {
        guard let hosts else { return [] }
        do {
            let listed = try hosts.hosts()
            withStateLock { storedHostsError = nil }
            return listed.map(mapHost)
        } catch {
            withStateLock { storedHostsError = error.localizedDescription }
            return []
        }
    }

    public func beginPairingQr(qrText: String, address: String) async -> PendingPairingRecord? {
        guard let hosts else { return nil }
        let pending = perform {
            try hosts.beginPairingQr(qrText: qrText, address: address)
        }
        return pending.map(mapPendingPairing)
    }

    public func beginPairingTyped(address: String, code: String) async -> PendingPairingRecord? {
        guard let hosts else { return nil }
        let pending = perform {
            try hosts.beginPairingTyped(address: address, code: code)
        }
        return pending.map(mapPendingPairing)
    }

    public func confirmPairing(pendingId: String) async -> PairedHostRecord? {
        guard let hosts else { return nil }
        let host = perform {
            try hosts.confirmPairing(pendingId: pendingId)
        }
        return host.map(mapHost)
    }

    public func rejectPairing(pendingId: String) async -> Bool {
        guard let hosts else { return false }
        hosts.rejectPairing(pendingId: pendingId)
        return true
    }

    public func forgetHost(envId: String) async -> Bool {
        guard let hosts else { return false }
        let result = perform {
            try hosts.forgetHost(envId: envId)
        }
        return result != nil
    }

    public func enableCoordination(envId: String, coordinationUrl: String) async -> HostModesRecord? {
        guard let hosts else { return nil }
        let modes = perform {
            try hosts.enableCoordination(envId: envId, coordinationUrl: coordinationUrl)
        }
        return modes.map(mapHostModes)
    }

    public func disableCoordination(envId: String) async -> HostModesRecord? {
        guard let hosts else { return nil }
        let modes = perform {
            try hosts.disableCoordination(envId: envId)
        }
        return modes.map(mapHostModes)
    }

    public func enableDirectPublic(envId: String, endpoint: String, allowedCidrs: [String], riskAcknowledged: Bool) async -> HostModesRecord? {
        guard let hosts else { return nil }
        let modes = perform {
            try hosts.enableDirectPublic(
                envId: envId,
                endpoint: endpoint,
                allowedCidrs: allowedCidrs,
                riskAcknowledged: riskAcknowledged
            )
        }
        return modes.map(mapHostModes)
    }

    public func disableDirectPublic(envId: String) async -> HostModesRecord? {
        guard let hosts else { return nil }
        let modes = perform {
            try hosts.disableDirectPublic(envId: envId)
        }
        return modes.map(mapHostModes)
    }

    public func setRouteOrder(envId: String, order: [RouteMode]) async -> HostModesRecord? {
        guard let hosts else { return nil }
        let modes = perform {
            try hosts.setRouteOrder(envId: envId, order: order.map(mobileRouteMode))
        }
        return modes.map(mapHostModes)
    }

    public func fetchRetiredIntents(envId: String) async throws -> [PendingOutboxItem] {
        guard let hosts else {
            let message = String(localized: "No paired hosts are available on this device.")
            recordMessage(message)
            throw AkortBridgeError.bridgeFailure(message: message)
        }
        do {
            let entries = try hosts.retiredIntents(envId: envId)
            clearError()
            return entries.map(mapOutbox)
        } catch {
            record(error)
            throw error
        }
    }

    public func discardRetiredIntents(envId: String, clientRequestIds: [String]) async -> UInt64 {
        guard let hosts else { return 0 }
        return perform {
            try hosts.discardRetiredIntents(envId: envId, clientRequestIds: clientRequestIds)
        } ?? 0
    }
}
#endif
