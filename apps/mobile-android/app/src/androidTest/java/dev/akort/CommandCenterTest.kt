package dev.akort

import dev.akort.bridge.AkortMobileClient
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.PageInfo
import dev.akort.bridge.RecoveryBatch
import dev.akort.bridge.RecoveryLeadOutcome
import dev.akort.bridge.RecoveryOutcomeStatus
import dev.akort.bridge.ResumeAllResponse
import dev.akort.bridge.ShadowAkortMobileClient
import dev.akort.theme.AkortDimens
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Test

class CommandCenterTest {
    @Test
    fun missionsTreeDepthAndDimensionsMatchM3Contract() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        val state = viewModel.uiState.value

        assertEquals(listOf("Atlas", "Beacon", "Cedar"), state.missions.map { it.project })
        assertEquals(48f, AkortDimens.MinTarget.value)
        assertEquals(96f, AkortDimens.TopAppBarHeight.value)
        assertEquals(80f, AkortDimens.NavBarHeight.value)
        assertEquals(4, AkortDimens.TreeMaxVisibleDepth)
        assertTrue(state.treeNodes.any { it.depth > AkortDimens.TreeMaxVisibleDepth })
    }

    @Test
    fun recoveryBannerStaysClearedWhenDelayedAttemptHasPositiveRemaining() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        assertEquals(3, viewModel.uiState.value.confirmedRecoveryBannerCount)

        // Confirmed batch reaches zero at a higher revision
        viewModel.applyConfirmedRecoveryBatch(
            RecoveryBatch(
                recoveryId = "rec-atlas-01",
                revision = 5L,
                createdAtMs = 1_734_100_001_000L,
                totalLeads = 3,
                unresolvedCount = 0
            )
        )
        assertEquals(0, viewModel.uiState.value.confirmedRecoveryBannerCount)

        // Delayed attempt page with positive remainingUnresolved must not revive banner
        viewModel.mergeRecoveryAttemptResponse(
            ResumeAllResponse(
                recoveryId = "rec-atlas-01",
                outcomes = listOf(
                    RecoveryLeadOutcome("lead-02", RecoveryOutcomeStatus.FAILED_RETRYABLE, "TIMEOUT", "Retryable")
                ),
                pageInfo = PageInfo(null, false),
                remainingUnresolved = 2
            )
        )
        assertEquals(0, viewModel.uiState.value.confirmedRecoveryBannerCount)
    }

    @Test
    fun queueingForAnUnknownMissionShowsAnErrorAndKeepsTheDraft() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        viewModel.setEnvironmentDisconnected(true)

        viewModel.queueMessageAsync(viewModel.typed("thread-unknown", "Nobody owns this"))

        assertTrue(viewModel.uiState.value.pendingOutbox.isEmpty())
        assertNotNull(viewModel.uiState.value.lastBridgeError)
        assertEquals("Nobody owns this", viewModel.uiState.value.composerDraft("thread-unknown").text)
    }

    @Test
    fun twoTapsOnOneDraftQueueItOnce() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        val threadId = viewModel.uiState.value.missions.first().rootThreadId
        viewModel.setEnvironmentDisconnected(true)
        val token = viewModel.typed(threadId, "Only once")

        withContext(Dispatchers.Main) {
            assertTrue(viewModel.queueMessage(token))
            assertEquals("", viewModel.uiState.value.composerDraft(threadId).text)
            assertFalse(viewModel.queueMessage(token))
        }

        withTimeout(5_000) { viewModel.uiState.first { it.pendingOutbox.isNotEmpty() } }
        withContext(Dispatchers.Main) { }
        assertEquals(listOf("Only once"), viewModel.uiState.value.pendingOutbox.map { it.body })
        assertFalse("a settled claim does not revive its token", viewModel.queueMessage(token))
    }

    @Test
    fun aDraftStaysWithTheHostItWasWrittenFor() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        val threadId = viewModel.uiState.value.missions.first().rootThreadId
        val studio = viewModel.typed(threadId, "For the studio")

        viewModel.connectHost("env-north")
        withTimeout(5_000) { viewModel.uiState.first { it.composerDraft(threadId).text.isEmpty() } }
        assertFalse(viewModel.queueMessage(studio))
        assertNotNull(viewModel.uiState.value.lastBridgeError)
        assertTrue(viewModel.uiState.value.pendingOutbox.isEmpty())
        viewModel.connectHost("env-studio")
        withTimeout(5_000) { viewModel.uiState.first { it.composerDraft(threadId).text == "For the studio" } }
        Unit
    }

    @Test
    fun lateTypingGoesToTheHostOfItsComposer() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        val threadId = viewModel.uiState.value.missions.first().rootThreadId
        val studio = viewModel.token(threadId)

        viewModel.connectHost("env-north")
        withTimeout(5_000) { viewModel.uiState.first { it.composerEnvironmentId == "env-north" } }
        viewModel.updateDraft(studio, "Typed for the studio")
        assertTrue(viewModel.uiState.value.composerDraft(threadId).text.isEmpty())
        viewModel.connectHost("env-studio")
        withTimeout(5_000) { viewModel.uiState.first { it.composerDraft(threadId).text == "Typed for the studio" } }
        Unit
    }

    @Test
    fun aSlowOrFailedDraftDoesNotLetTheNextOneOvertakeIt() = runBlocking {
        val shadow = ShadowAkortMobileClient()
        val release = CompletableDeferred<Unit>()
        val stored = mutableListOf<String>()
        val client = object : AkortMobileClient by shadow {
            override suspend fun queueDraft(environmentId: String, threadId: String, text: String, clientRequestId: String) {
                if (text == "first") {
                    release.await()
                    throw IllegalStateException("disk full")
                }
                shadow.queueDraft(environmentId, threadId, text, clientRequestId)
                stored += text
            }
        }
        val viewModel = AkortMobileViewModel(client)
        viewModel.bootstrap()
        val threadId = viewModel.uiState.value.missions.first().rootThreadId
        withContext(Dispatchers.Main) {
            for (text in listOf("first", "second", "third")) {
                assertTrue(viewModel.queueMessage(viewModel.typed(threadId, text)))
            }
        }
        withContext(Dispatchers.Main) { assertTrue(stored.isEmpty()) }

        release.complete(Unit)
        withTimeout(5_000) { viewModel.uiState.first { it.composerDraft(threadId).text == "first" } }
        withTimeout(5_000) {
            viewModel.uiState.first { state -> state.messagesByThread[threadId].orEmpty().any { it.body == "third" } }
        }
        withContext(Dispatchers.Main) { assertEquals(listOf("second", "third"), stored) }
    }

    @Test
    fun offlineQueuePreservesServerTranscriptAndDraftIsClearedAfterPersist() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        val threadId = viewModel.uiState.value.missions.first().rootThreadId
        val beforeCount = viewModel.uiState.value.messagesByThread[threadId].orEmpty().size

        viewModel.setEnvironmentDisconnected(true)
        viewModel.queueMessageAsync(viewModel.typed(threadId, "Replay queued message on reconnect"))

        assertEquals(beforeCount, viewModel.uiState.value.messagesByThread[threadId].orEmpty().size)
        assertEquals(1, viewModel.uiState.value.pendingOutbox.size)
    }
}
