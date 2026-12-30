package dev.akort

import dev.akort.bridge.AkortMobileClient
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.DraftKeys
import dev.akort.bridge.DraftSlot
import dev.akort.bridge.Drafts
import dev.akort.bridge.ReceiptRecord
import dev.akort.bridge.ShadowAkortMobileClient
import dev.akort.bridge.SteerMethod
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class DraftStoreTest {
    private val studio = DraftSlot("env-studio", "thread-1")
    private val north = DraftSlot("env-north", "thread-1")

    @Test
    fun twoHostsWithTheSameThreadIdKeepTheirOwnText() {
        val drafts = Drafts().write(studio, "studio text").write(north, "north text")
        val (rest, taken) = drafts.claim(listOf(drafts[studio].token))!!

        assertEquals("studio text", taken.single().text)
        assertEquals("", rest[studio].text)
        assertEquals("north text", rest[north].text)
        assertNull("a spent token takes nothing", rest.claim(listOf(taken.single().token)))
        assertEquals("studio text\ntyped since", rest.write(studio, "typed since").restore(taken)[studio].text)
        assertEquals("north text", rest.restore(taken)[north].text)
    }

    @Test
    fun aClaimTakesAllOfItsDraftsOrNone() {
        val title = DraftSlot("env-studio", DraftKeys.NEW_MISSION_TITLE)
        val drafts = Drafts().write(title, "old title").write(studio, "prompt")
        val stale = listOf(drafts[studio].token, drafts[title].token)
        val edited = drafts.write(title, "new title")

        assertNull(edited.claim(stale))
        assertEquals("prompt", edited[studio].text)
    }

    @Test
    fun aForgottenHostLosesItsDraftsAndNoOtherHostGetsThem() {
        val drafts = Drafts().write(studio, "studio text").write(north, "north text").withoutHost("env-studio")

        assertEquals("", drafts[studio].text)
        assertEquals("north text", drafts[north].text)
    }

    @Test
    fun textTypedBeforeAnyHostGoesToTheFirstHostOnly() {
        val early = Drafts().write(DraftSlot("", "thread-1"), "early")
        val shown = early.withFirstHost("env-studio").withFirstHost("env-north")
        val late = shown.write(early[DraftSlot("", "thread-1")].token.slot, "early, late")

        assertEquals("early", shown[studio].text)
        assertEquals("early, late", late[studio].text)
        assertEquals("", late[north].text)
    }

    @Test
    fun savedTextsComeBackUnderTheirOwnHostAndNeverOverANewerStore() {
        val saved = Drafts().write(studio, "studio text").write(north, " ").savedTexts()

        assertEquals(mapOf(studio to "studio text"), saved)
        assertEquals("studio text", Drafts().withSavedTexts(saved)[studio].text)
        assertEquals("", Drafts().withSavedTexts(saved)[north].text)
        val used = Drafts().write(studio, "sent")
        val (sent, _) = used.claim(listOf(used[studio].token))!!
        assertEquals("a sent text does not come back", "", sent.withSavedTexts(saved)[studio].text)
    }

    @Test
    fun savedTextsSurviveTheInstanceState() {
        val saved = mapOf(studio to "studio text", north to "north text", studio.copy(key = DraftKeys.reply("req/1")) to "a\nb")

        assertEquals(saved, readDrafts(writeDrafts(saved)))
    }

    @Test
    fun aFailedFormGivesEveryTextBackToTheHostItWasWrittenFor() = runBlocking {
        val shadow = ShadowAkortMobileClient()
        val release = CompletableDeferred<Unit>()
        val client = object : AkortMobileClient by shadow {
            override suspend fun sendMessage(environmentId: String, threadId: String, text: String): ReceiptRecord {
                release.await()
                throw IllegalStateException("not sent: $environmentId $threadId $text")
            }
        }
        val viewModel = AkortMobileViewModel(client)
        viewModel.bootstrap()
        val threadId = viewModel.uiState.value.missions.first().rootThreadId
        val title = viewModel.typed(DraftKeys.NEW_MISSION_TITLE, "Title")
        val prompt = viewModel.typed(DraftKeys.NEW_MISSION_PROMPT, "Prompt")

        assertTrue(viewModel.sendNewMission(threadId, title, prompt))
        assertFalse(viewModel.sendNewMission(threadId, title, prompt))
        viewModel.connectHost("env-north")
        withTimeout(5_000) { viewModel.uiState.first { it.composerEnvironmentId == "env-north" } }
        release.complete(Unit)

        val state = withTimeout(5_000) {
            viewModel.uiState.first { it.drafts[prompt.slot].text == "Prompt" && it.drafts[title.slot].text == "Title" }
        }
        assertEquals("", state.composerDraft(DraftKeys.NEW_MISSION_PROMPT).text)
        assertEquals("", state.composerDraft(DraftKeys.NEW_MISSION_TITLE).text)
    }

    @Test
    fun textForTheSessionIsRefusedWhenAnotherHostIsConnected() = runBlocking {
        val shadow = ShadowAkortMobileClient()
        var steered = 0
        var session = "env-studio"
        val client = object : AkortMobileClient by shadow {
            override fun sessionEnvironmentId(): String = session
            override suspend fun steerAgent(
                agentId: String,
                turnId: String,
                method: SteerMethod,
                text: String?,
                promoteItemId: String?
            ): ReceiptRecord {
                steered += 1
                return shadow.steerAgent(agentId, turnId, method, text, promoteItemId)
            }
        }
        val viewModel = AkortMobileViewModel(client)
        viewModel.bootstrap()
        val draft = viewModel.typed("thread-atlas-root", "Only for the studio")

        session = "env-north"
        viewModel.steerAgent("node-root", draft)

        val state = withTimeout(5_000) { viewModel.uiState.first { it.drafts[draft.slot].text == "Only for the studio" && it.lastBridgeError != null } }
        assertNotNull(state.lastBridgeError)
        assertEquals(0, steered)
    }

    @Test
    fun aReplyClearsOnlyItsOwnDraft() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        val requests = viewModel.uiState.value.needsYouItems.filter { it.desktopOutcome == null }.map { it.requestId }
        viewModel.typed(DraftKeys.reply("req-other"), "Later")
        val requestId = requests.first()

        viewModel.submitNeedsYouReply(requestId, viewModel.typed(DraftKeys.reply(requestId), "My own words"))

        val state = withTimeout(5_000) { viewModel.uiState.first { state -> state.needsYouItems.none { it.requestId == requestId && it.desktopOutcome == null } } }
        assertEquals("", state.composerDraft(DraftKeys.reply(requestId)).text)
        assertEquals("Later", state.composerDraft(DraftKeys.reply("req-other")).text)
    }
}
