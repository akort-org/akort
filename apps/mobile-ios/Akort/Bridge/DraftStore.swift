import Foundation

/// Where one text lives: the host it is written for, and a thread id or one of `DraftKeys` on that host.
public struct DraftSlot: Hashable, Sendable {
    public let environmentId: String
    public let key: String
}

/// Names one state of one draft; it comes from `Drafts` with the text and is spent by the first tap that uses it.
public struct DraftToken: Hashable, Sendable {
    public let slot: DraftSlot
    public let revision: UInt64
}

/// What a text field shows, and the token it hands back.
public struct ComposerDraft: Equatable, Sendable {
    public let token: DraftToken
    public let text: String

    public var isBlank: Bool { trimmedText.isEmpty }
    public var trimmedText: String { text.trimmingCharacters(in: .whitespacesAndNewlines) }
}

/// One message from the tap until it settles, with the drafts it took.
public struct DraftClaim: Equatable, Sendable {
    public let requestId: String
    public let environmentId: String
    public let threadId: String
    public let text: String
    let taken: [ComposerDraft]
}

/// Keys of the texts that do not belong to a thread composer.
public enum DraftKeys {
    static let formPrefix = "form:"
    public static let newMissionPrompt = "form:new_mission/prompt"
    public static let adoptNode = "form:adopt/node"
    public static let adoptAgent = "form:adopt/agent"
    public static let grantThread = "form:grant/thread"
    public static let grantGrantee = "form:grant/grantee"
    public static let updateGraceSecs = "form:update_policy/grace_secs"

    public static func reviseFeedback(_ nodeId: String) -> String { "form:gate_revise/\(nodeId)" }
    public static func waiveReason(_ nodeId: String) -> String { "form:gate_waive/\(nodeId)" }
    public static func reply(_ requestId: String) -> String { "form:reply/\(requestId)" }
    public static func outboxEdit(_ clientRequestId: String) -> String { "form:outbox_edit/\(clientRequestId)" }
    public static func threadGrantee(_ threadId: String) -> String { "form:thread_grantee/\(threadId)" }
    public static func modelQuota(roleKey: String, modelKey: String) -> String { "form:model_quota/\(roleKey)/\(modelKey)" }
    public static func accountSource(_ sourceId: String?, _ field: String) -> String {
        "form:account_source/\(sourceId ?? "")/\(field)"
    }
}

/// The only store of text that can go to a host; every change of a draft gives it a new revision.
public struct Drafts: Equatable, Sendable {
    private var entries: [DraftSlot: ComposerDraft] = [:]
    private var lastRevision: UInt64 = 0
    private var firstHost = ""

    public init() {}

    // Text typed before any host was known belongs to the first host that was shown.
    private func home(_ slot: DraftSlot) -> DraftSlot {
        slot.environmentId.isEmpty ? DraftSlot(environmentId: firstHost, key: slot.key) : slot
    }

    public subscript(slot: DraftSlot) -> ComposerDraft {
        let home = home(slot)
        return entries[home] ?? ComposerDraft(token: DraftToken(slot: home, revision: 0), text: "")
    }

    /// The non-empty thread composers of one host.
    public func threadDrafts(environmentId: String) -> [ComposerDraft] {
        entries.values
            .filter { $0.token.slot.environmentId == environmentId && !$0.token.slot.key.hasPrefix(DraftKeys.formPrefix) && !$0.isBlank }
            .sorted { $0.token.slot.key < $1.token.slot.key }
    }

    public mutating func write(_ slot: DraftSlot, _ text: String) {
        let home = home(slot)
        lastRevision += 1
        entries[home] = ComposerDraft(token: DraftToken(slot: home, revision: lastRevision), text: text)
    }

    /// Takes the drafts out, all or none; nil when one of the tokens is stale.
    public mutating func claim(_ tokens: [DraftToken]) -> [ComposerDraft]? {
        let taken = tokens.map { self[$0.slot] }
        guard taken.map(\.token) == tokens else { return nil }
        for token in tokens {
            entries[token.slot] = nil
        }
        return taken
    }

    /// Gives taken drafts back to their own slots, before anything written there since.
    public mutating func restore(_ taken: [ComposerDraft]) {
        for draft in taken where draft.token.revision > 0 {
            let current = self[draft.token.slot]
            write(draft.token.slot, current.isBlank ? draft.text : draft.text + "\n" + current.text)
        }
    }

    public mutating func removeHost(_ environmentId: String) {
        entries = entries.filter { $0.key.environmentId != environmentId }
    }

    /// Names the host of the texts that were typed before any host was known.
    public mutating func adoptFirstHost(_ environmentId: String) {
        guard firstHost.isEmpty, !environmentId.isEmpty else { return }
        let unaddressed = entries.values.filter { $0.token.slot.environmentId.isEmpty }
        removeHost("")
        firstHost = environmentId
        for draft in unaddressed {
            write(draft.token.slot, draft.text)
        }
    }
}
