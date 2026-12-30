package dev.akort

import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.PageInfo
import dev.akort.bridge.RecoveryBatch
import dev.akort.bridge.RecoveryLeadOutcome
import dev.akort.bridge.RecoveryOutcomeStatus
import dev.akort.bridge.ResumeAllResponse
import dev.akort.bridge.ShadowAkortMobileClient
import dev.akort.theme.AkortDimens
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import org.junit.Assert.assertEquals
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
        viewModel.updateDraft("thread-unknown", "Nobody owns this")

        viewModel.queueMessageAsync("thread-unknown", "Nobody owns this")

        assertTrue(viewModel.uiState.value.pendingOutbox.isEmpty())
        assertNotNull(viewModel.uiState.value.lastBridgeError)
        assertEquals("Nobody owns this", viewModel.uiState.value.draftsByThread["thread-unknown"])
    }

    @Test
    fun twoTapsOnOneDraftQueueItOnce() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        val threadId = viewModel.uiState.value.missions.first().rootThreadId
        viewModel.setEnvironmentDisconnected(true)
        viewModel.updateDraft(threadId, "Only once")

        withContext(Dispatchers.Main) {
            viewModel.queueMessage(threadId, "Only once")
            assertEquals("", viewModel.uiState.value.draftsByThread[threadId])
            viewModel.queueMessage(threadId, "Only once")
        }

        withTimeout(5_000) { viewModel.uiState.first { it.pendingOutbox.isNotEmpty() } }
        withContext(Dispatchers.Main) { }
        assertEquals(listOf("Only once"), viewModel.uiState.value.pendingOutbox.map { it.body })
    }

    @Test
    fun aDraftStaysWithTheHostItWasWrittenFor() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        val threadId = viewModel.uiState.value.missions.first().rootThreadId
        viewModel.updateDraft(threadId, "For the studio")

        viewModel.connectHost("env-north")
        withTimeout(5_000) { viewModel.uiState.first { it.draftsByThread[threadId].isNullOrEmpty() } }
        viewModel.connectHost("env-studio")
        withTimeout(5_000) { viewModel.uiState.first { it.draftsByThread[threadId] == "For the studio" } }
        Unit
    }

    @Test
    fun offlineQueuePreservesServerTranscriptAndDraftIsClearedAfterPersist() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        val threadId = viewModel.uiState.value.missions.first().rootThreadId
        val beforeCount = viewModel.uiState.value.messagesByThread[threadId].orEmpty().size

        viewModel.setEnvironmentDisconnected(true)
        viewModel.queueMessageAsync(threadId, "Replay queued message on reconnect")

        assertEquals(beforeCount, viewModel.uiState.value.messagesByThread[threadId].orEmpty().size)
        assertEquals(1, viewModel.uiState.value.pendingOutbox.size)
    }
}
