package dev.akort.bridge

/** Where one text lives: the host it is written for, and a thread id or one of [DraftKeys] on that host. */
data class DraftSlot(val environmentId: String, val key: String)

/** Names one state of one draft; it comes from [Drafts] with the text and is spent by the first tap that uses it. */
data class DraftToken(val slot: DraftSlot, val revision: Long)

/** What a text field shows, and the token it hands back. */
data class ComposerDraft(val token: DraftToken, val text: String)

/** One message from the tap until it settles, with the drafts it took. */
data class DraftClaim(
    val requestId: String,
    val environmentId: String,
    val threadId: String,
    val text: String,
    val taken: List<ComposerDraft>
)

/** Keys of the texts that do not belong to a thread composer. */
object DraftKeys {
    const val NEW_MISSION_THREAD = "form:new_mission/thread"
    const val NEW_MISSION_TITLE = "form:new_mission/title"
    const val NEW_MISSION_PROMPT = "form:new_mission/prompt"
    const val ADOPT_NODE = "form:adopt/node"
    const val ADOPT_AGENT = "form:adopt/agent"
    const val GRANT_THREAD = "form:grant/thread"
    const val GRANT_GRANTEE = "form:grant/grantee"
    const val FALLBACK_OUTAGE_SECS = "form:fallback/outage_secs"

    fun reviseFeedback(nodeId: String) = "form:gate_revise/$nodeId"
    fun waiveReason(nodeId: String) = "form:gate_waive/$nodeId"
    fun reply(requestId: String) = "form:reply/$requestId"
    fun outboxEdit(clientRequestId: String) = "form:outbox_edit/$clientRequestId"
    fun accountSource(sourceId: String?, field: String) = "form:account_source/${sourceId.orEmpty()}/$field"
}

/** The only store of text that can go to a host; every change makes a new value with a new revision. */
data class Drafts(
    private val entries: Map<DraftSlot, ComposerDraft> = emptyMap(),
    private val lastRevision: Long = 0L,
    private val firstHost: String = ""
) {
    // Text typed before any host was known belongs to the first host that was shown.
    private fun home(slot: DraftSlot) = if (slot.environmentId.isEmpty()) slot.copy(environmentId = firstHost) else slot

    /** Null when nothing was typed there since the last submit. */
    fun stored(slot: DraftSlot): ComposerDraft? = entries[home(slot)]

    operator fun get(slot: DraftSlot): ComposerDraft = stored(slot) ?: ComposerDraft(DraftToken(home(slot), 0L), "")

    fun write(slot: DraftSlot, text: String): Drafts {
        val home = home(slot)
        val revision = lastRevision + 1L
        return copy(entries = entries + (home to ComposerDraft(DraftToken(home, revision), text)), lastRevision = revision)
    }

    /** Takes the drafts out, all or none; null when one of the tokens is stale. */
    fun claim(tokens: List<DraftToken>): Pair<Drafts, List<ComposerDraft>>? {
        val taken = tokens.map { this[it.slot] }
        if (taken.map { it.token } != tokens) return null
        return copy(entries = entries - tokens.map { it.slot }.toSet()) to taken
    }

    /** Gives taken drafts back to their own slots, before anything written there since. */
    fun restore(taken: List<ComposerDraft>): Drafts = taken.filter { it.token.revision > 0L }.fold(this) { drafts, draft ->
        val current = drafts[draft.token.slot].text
        drafts.write(draft.token.slot, if (current.isBlank()) draft.text else "${draft.text}\n$current")
    }

    fun withoutHost(environmentId: String): Drafts = copy(entries = entries.filterKeys { it.environmentId != environmentId })

    /** Names the host of the texts that were typed before any host was known. */
    fun withFirstHost(environmentId: String): Drafts {
        if (firstHost.isNotEmpty()) return this
        val unaddressed = entries.values.filter { it.token.slot.environmentId.isEmpty() }
        return unaddressed.fold(withoutHost("").copy(firstHost = environmentId)) { drafts, draft ->
            val slot = draft.token.slot.copy(environmentId = environmentId)
            val stored = drafts[slot].text
            drafts.write(slot, if (stored.isBlank()) draft.text else "$stored\n${draft.text}")
        }
    }

    /** What outlives the process, by host and key. */
    fun savedTexts(): Map<DraftSlot, String> = entries.filterValues { it.text.isNotBlank() }.mapValues { it.value.text }

    /** Only a store that nothing was written to takes saved texts, so a sent text never comes back. */
    fun withSavedTexts(texts: Map<DraftSlot, String>): Drafts =
        if (lastRevision > 0L) this else texts.entries.fold(this) { drafts, (slot, text) -> drafts.write(slot, text) }
}
