package dev.akort

import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.DraftToken

internal fun AkortMobileViewModel.token(key: String): DraftToken = uiState.value.composerDraft(key).token

/** Types a text the way a field does, and returns the token the next tap hands back. */
internal fun AkortMobileViewModel.typed(key: String, text: String): DraftToken {
    updateDraft(token(key), text)
    return token(key)
}

internal fun AkortMobileViewModel.textOf(token: DraftToken): String = uiState.value.drafts[token.slot].text
