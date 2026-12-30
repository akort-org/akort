package dev.akort

import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.assertTextContains
import androidx.compose.ui.test.hasTestTag
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollToNode
import androidx.compose.ui.test.performTextInput
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.DraftKeys
import dev.akort.bridge.ShadowAkortMobileClient
import dev.akort.theme.AkortTheme
import dev.akort.ui.PlanPrActions
import dev.akort.ui.PlanPrScreen
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test

class DraftIsolationTest {
    @get:Rule
    val composeRule = createComposeRule()

    @Test
    fun theHostPickerOfThePlanPrFormNeverMovesItsText() {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        runBlocking { viewModel.bootstrap() }
        composeRule.setContent {
            val state by viewModel.uiState.collectAsState()
            AkortTheme { PlanPrScreen(state = state, actions = PlanPrActions.from(viewModel)) }
        }
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.new_mission.panel"))
        composeRule.onNodeWithTag("plan_pr.new_mission.title_input").performTextInput("Studio title")
        composeRule.onNodeWithTag("plan_pr.new_mission.prompt_input").performTextInput("For the studio")
        val studioPrompt = viewModel.token(DraftKeys.NEW_MISSION_PROMPT)

        pickHost(viewModel, "env-north")
        assertEquals("", viewModel.uiState.value.composerDraft(DraftKeys.NEW_MISSION_PROMPT).text)
        composeRule.onNodeWithTag("plan_pr.new_mission.queue").assertIsNotEnabled()

        // A callback of the field that was on screen before the switch arrives late.
        viewModel.updateDraft(studioPrompt, "For the studio, late")
        assertEquals("", viewModel.uiState.value.composerDraft(DraftKeys.NEW_MISSION_PROMPT).text)
        assertTrue(viewModel.uiState.value.pendingOutbox.isEmpty())

        pickHost(viewModel, "env-studio")
        composeRule.onNodeWithTag("plan_pr.new_mission.title_input").assertTextContains("Studio title")
        composeRule.onNodeWithTag("plan_pr.new_mission.prompt_input").assertTextContains("For the studio, late")
        composeRule.onNodeWithTag("plan_pr.new_mission.queue").assertIsEnabled()
    }

    private fun pickHost(viewModel: AkortMobileViewModel, envId: String) {
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.new_mission.panel"))
        composeRule.onNodeWithTag("plan_pr.new_mission.hosts").performScrollToNode(hasTestTag("plan_pr.new_mission.host.$envId"))
        composeRule.onNodeWithTag("plan_pr.new_mission.host.$envId").performClick()
        composeRule.waitUntil(timeoutMillis = 5_000L) {
            val state = viewModel.uiState.value
            state.composerEnvironmentId == envId && state.missions.isNotEmpty() && !state.isBootstrapping
        }
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.new_mission.panel"))
    }
}
