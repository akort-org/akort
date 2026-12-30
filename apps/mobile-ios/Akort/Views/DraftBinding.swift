import SwiftUI

extension AkortMobileStore {
    /// Shows the draft of the token's own slot and writes to it, whatever host is on screen when the text arrives.
    func draftBinding(_ token: DraftToken) -> Binding<String> {
        Binding(
            get: { self.drafts[token.slot].text },
            set: { self.updateDraft(token, text: $0) }
        )
    }
}
