@testable import Akort

@MainActor
extension AkortMobileStore {
    /// Types a text the way a field does, and returns what the next tap hands back.
    @discardableResult
    func type(_ text: String, into key: String) -> ComposerDraft {
        updateDraft(composerDraft(key).token, text: text)
        return composerDraft(key)
    }

    @discardableResult
    func queueMessageAsync(threadId: String, text: String) async -> Bool {
        guard let claim = claimDraft(type(text, into: threadId).token) else { return false }
        return await queueDraft(claim)
    }
}
