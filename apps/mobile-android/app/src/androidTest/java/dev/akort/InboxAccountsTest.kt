package dev.akort

import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.assertTextContains
import androidx.compose.ui.test.hasTestTag
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.onNodeWithText
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollToNode
import androidx.compose.ui.test.performTextInput
import androidx.compose.ui.test.performTextReplacement
import dev.akort.bridge.AccountDrainPolicy
import dev.akort.bridge.AccountLifecycleStatus
import dev.akort.bridge.AccountRefreshOwner
import dev.akort.bridge.AccountSourceInput
import dev.akort.bridge.AccountSourceKind
import dev.akort.bridge.AkortMobileClient
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.AkortUiState
import dev.akort.bridge.ApprovalDecision
import dev.akort.bridge.BackendMode
import dev.akort.bridge.CapabilitySupport
import dev.akort.bridge.DesignGateState
import dev.akort.bridge.DocContent
import dev.akort.bridge.DocKind
import dev.akort.bridge.FailbackPolicy
import dev.akort.bridge.PendingOutboxItem
import dev.akort.bridge.RouteMode
import dev.akort.bridge.ShadowAkortMobileClient
import dev.akort.bridge.ThreadReadGranteeKind
import dev.akort.bridge.UpdateApplyTarget
import dev.akort.bridge.UpdateChannel
import dev.akort.bridge.UpdateDrainMode
import dev.akort.bridge.UpdatePhase
import dev.akort.bridge.UpdatePolicyRecord
import dev.akort.theme.AkortTheme
import dev.akort.ui.AccountsScreen
import dev.akort.ui.InboxScreen
import dev.akort.ui.PlanPrActions
import dev.akort.ui.PlanPrScreen
import dev.akort.ui.SettingsScreen
import dev.akort.ui.inbox.AccountsActions
import dev.akort.ui.inbox.InboxActions
import dev.akort.ui.inbox.SettingsActions
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test

class InboxAccountsTest {
    @get:Rule
    val composeRule = createComposeRule()

    @Test
    fun inboxScarceModelAndBrowserApprovalsAndOfflineGuardWork() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()

        var approvedModelRequestId: String? = null
        var browserDecision: Pair<String, ApprovalDecision>? = null
        var toggledPolicyRequireApproval: Boolean? = null

        composeRule.setContent {
            val state by viewModel.uiState.collectAsState()
            AkortTheme {
                InboxScreen(
                    state = state,
                    onSubmitAnswer = viewModel::submitNeedsYouAnswer,
                    actions = InboxActions.from(viewModel).copy(
                        onApproveModel = { id, binding ->
                            approvedModelRequestId = id
                            viewModel.approveModel(id, binding)
                        },
                        onAnswerBrowserOrigin = { id, decision ->
                            browserDecision = id to decision
                            viewModel.answerBrowserOriginApproval(id, decision)
                        },
                        onSaveModelApprovalPolicy = { policy ->
                            toggledPolicyRequireApproval = policy.requireOwnerApproval
                            viewModel.saveModelApprovalPolicy(policy)
                        }
                    )
                )
            }
        }

        // Offline guard disables approval controls and policy toggle, and surfaces offline banner
        viewModel.setEnvironmentDisconnected(true)
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("inbox.offline_banner").assertIsDisplayed()
        composeRule.onNodeWithTag("inbox.filters").performScrollToNode(hasTestTag("inbox.filter.Models"))
        composeRule.onNodeWithTag("inbox.filter.Models").performClick()
        composeRule.onNodeWithTag("inbox.model.approve.req-atlas-model-approval").assertIsNotEnabled()
        composeRule.onNodeWithTag("inbox.model.deny.req-atlas-model-approval").assertIsNotEnabled()
        composeRule.onNodeWithTag("inbox.list")
            .performScrollToNode(hasTestTag("inbox.model_policy.coordinator.claude-opus-4.1"))
        composeRule.onNodeWithTag("inbox.model_policy.toggle.coordinator.claude-opus-4.1").assertIsNotEnabled()

        // Reconnect enables scarce-model approval and policy reverse-state toggle
        viewModel.setEnvironmentDisconnected(false)
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("inbox.list")
            .performScrollToNode(hasTestTag("inbox.card.req-atlas-model-approval"))
        composeRule.onNodeWithTag("inbox.model.approve.req-atlas-model-approval")
            .assertIsEnabled()
            .performClick()
        composeRule.waitForIdle()
        assertEquals("req-atlas-model-approval", approvedModelRequestId)

        composeRule.onNodeWithTag("inbox.list")
            .performScrollToNode(hasTestTag("inbox.model_policy.coordinator.claude-opus-4.1"))
        composeRule.onNodeWithTag("inbox.model_policy.toggle.coordinator.claude-opus-4.1")
            .assertIsEnabled()
            .performClick()
        composeRule.waitForIdle()
        assertEquals(false, toggledPolicyRequireApproval)

        // Browser origin approval supports AllowOnce / AllowScope / Deny
        composeRule.onNodeWithTag("inbox.list").performScrollToNode(hasTestTag("inbox.filters"))
        composeRule.onNodeWithTag("inbox.filters").performScrollToNode(hasTestTag("inbox.filter.Browser"))
        composeRule.onNodeWithTag("inbox.filter.Browser").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("inbox.browser.allow_scope.req-atlas-browser-origin")
            .assertIsEnabled()
            .performClick()
        composeRule.waitForIdle()
        assertEquals("req-atlas-browser-origin" to ApprovalDecision.AllowScope, browserDecision)
    }

    @Test
    fun inboxDesignGatesAndThreadGrantsSupportReverseStates() = runBlocking {
        val client = ShadowAkortMobileClient()
        val viewModel = AkortMobileViewModel(client)
        viewModel.bootstrap()

        // Verify reverse cycle at bridge layer: Approved -> Revise -> Approved, and Waive
        val rootGate = viewModel.uiState.value.designGates.first { it.nodeId == "node-root" }
        assertEquals(DesignGateState.Approved, rootGate.state)
        assertTrue(
            client.reviseDesign(
                nodeId = rootGate.nodeId,
                reviewedStructuralRevision = rootGate.nodeStructuralRevision!!,
                artifactRevision = rootGate.artifact!!.revision,
                feedback = "Tighten pin spacing"
            )
        )
        assertEquals(DesignGateState.Revise, client.refreshDesignGate("node-root")?.state)
        assertTrue(
            client.approveDesign(
                nodeId = rootGate.nodeId,
                reviewedStructuralRevision = rootGate.nodeStructuralRevision!!,
                artifactRevision = rootGate.artifact!!.revision,
                contentDigest = rootGate.artifact!!.contentDigest
            )
        )
        assertEquals(DesignGateState.Approved, client.refreshDesignGate("node-root")?.state)

        // Verify thread read grant reverse cycle: Active -> Revoke -> Re-grant
        val grant = viewModel.uiState.value.threadReadGrants.first()
        assertNull(grant.revokedAtMs)
        assertTrue(client.revokeThreadReadGrant(grant.id))
        val afterRevoke = client.refreshThreadReadGrants().first { it.id == grant.id }
        assertNotNull(afterRevoke.revokedAtMs)
        assertTrue(client.createThreadReadGrant(grant.threadId, grant.granteeId, ThreadReadGranteeKind.Agent))
        assertTrue(client.refreshThreadReadGrants().any { it.threadId == grant.threadId && it.revokedAtMs == null })
        viewModel.bootstrap()

        // Verify Compose UI renders Gates & Grants reverse controls
        var revokedGrantId: String? = null
        composeRule.setContent {
            val state by viewModel.uiState.collectAsState()
            AkortTheme {
                InboxScreen(
                    state = state,
                    onSubmitAnswer = viewModel::submitNeedsYouAnswer,
                    actions = InboxActions.from(viewModel).copy(
                        onRevokeThreadReadGrant = { id ->
                            revokedGrantId = id
                            viewModel.revokeThreadReadGrant(id)
                        }
                    )
                )
            }
        }

        composeRule.onNodeWithTag("inbox.filters").performScrollToNode(hasTestTag("inbox.filter.GatesGrants"))
        composeRule.onNodeWithTag("inbox.filter.GatesGrants").performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("inbox.list").performScrollToNode(hasTestTag("inbox.design_gate.node-root"))
        composeRule.onNodeWithTag("inbox.design_gate.revise.node-root")
            .assertIsDisplayed()
        // Revoked grant with an active duplicate must not offer Re-grant
        composeRule.onNodeWithTag("inbox.list").performScrollToNode(hasTestTag("inbox.grant.${grant.id}"))
        composeRule.onNodeWithTag("inbox.grant.regrant.${grant.id}").assertDoesNotExist()
        // Active duplicate grant can be revoked
        val activeGrant = viewModel.uiState.value.threadReadGrants.first { it.revokedAtMs == null }
        composeRule.onNodeWithTag("inbox.list").performScrollToNode(hasTestTag("inbox.grant.${activeGrant.id}"))
        composeRule.onNodeWithTag("inbox.grant.revoke.${activeGrant.id}")
            .performClick()
        composeRule.waitForIdle()
        assertEquals(activeGrant.id, revokedGrantId)
    }

    @Test
    fun inboxOfflineHostBoundOutboxSupportsEditCancelAndFlush() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()
        val threadId = viewModel.uiState.value.missions.first().rootThreadId

        viewModel.setEnvironmentDisconnected(true)
        viewModel.queueMessageAsync(viewModel.typed(threadId, "Initial queued command"))
        val queuedItem = viewModel.uiState.value.pendingOutbox.single()
        assertEquals("env-studio", queuedItem.environmentId)
        assertEquals("android-local", queuedItem.deviceId)

        var editedPayload: Pair<String, String>? = null
        var cancelledId: String? = null
        var flushed = false

        composeRule.setContent {
            val state by viewModel.uiState.collectAsState()
            AkortTheme {
                InboxScreen(
                    state = state,
                    onSubmitAnswer = viewModel::submitNeedsYouAnswer,
                    actions = InboxActions.from(viewModel).copy(
                        onEditOutboxEntry = { id, body ->
                            editedPayload = id to viewModel.textOf(body)
                            viewModel.editOutboxEntry(id, body)
                        },
                        onCancelOutboxEntry = { id ->
                            cancelledId = id
                            viewModel.cancelOutboxEntry(id)
                        },
                        onFlushOutbox = {
                            flushed = true
                            viewModel.flushOutbox()
                        }
                    )
                )
            }
        }

        composeRule.onNodeWithTag("inbox.outbox.panel").assertIsDisplayed()
        composeRule.onNodeWithTag("inbox.outbox.item.${queuedItem.clientRequestId}").assertIsDisplayed()
        composeRule.onNodeWithTag("inbox.outbox.flush").assertIsNotEnabled()
        composeRule.onNodeWithTag("inbox.outbox.retired.env-north").assertIsDisplayed()

        // Edit queued message via dialog
        composeRule.onNodeWithTag("inbox.outbox.edit.${queuedItem.clientRequestId}").performClick()
        composeRule.onNodeWithTag("inbox.outbox.edit_input").performTextReplacement("Updated queued command")
        composeRule.onNodeWithTag("inbox.outbox.edit_save").performClick()
        composeRule.waitForIdle()
        assertEquals(queuedItem.clientRequestId to "Updated queued command", editedPayload)

        // Cancel requires confirmation dialog (pre-confirm is a no-op)
        composeRule.onNodeWithTag("inbox.outbox.cancel.${queuedItem.clientRequestId}").performClick()
        composeRule.waitForIdle()
        assertNull(cancelledId)
        composeRule.onNodeWithTag("inbox.outbox.cancel_confirm").performClick()
        composeRule.waitForIdle()
        assertEquals(queuedItem.clientRequestId, cancelledId)

        // Queue another item offline, reconnect, and click Flush
        viewModel.queueMessageAsync(viewModel.typed(threadId, "Second queued command"))
        viewModel.setEnvironmentDisconnected(false)
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("inbox.outbox.flush").assertIsEnabled().performClick()
        composeRule.waitForIdle()
        assertTrue(flushed)
    }

    @Test
    fun accountsUnifiedPoolRenders5h7dBarsAndSupportsMutationsAndFallback() = runBlocking {
        val client = ShadowAkortMobileClient()
        val viewModel = AkortMobileViewModel(client)
        viewModel.bootstrap()

        // Add second Claude source so reorder within harness is exercisable
        val added = client.addAccountSource(
            AccountSourceInput(
                kind = AccountSourceKind.Custom,
                harnessKey = "claude",
                label = "Claude Backup",
                refreshOwner = AccountRefreshOwner.CliProxy,
                upstreamIdentity = "backup@akort.dev"
            )
        )
        assertNotNull(added)
        val reordered = client.reorderAccountSources("claude", listOf(added!!.id, "src-claude-team"))
        assertEquals(listOf(added.id, "src-claude-team"), reordered.map { it.id })
        assertEquals(false, client.setAccountSourceEnabled(added.id, false)?.enabled)
        assertEquals(true, client.setAccountSourceEnabled(added.id, true)?.enabled)
        assertTrue(client.removeAccountSource(added.id))

        var toggledSource: Pair<String, Boolean>? = null
        var statusUpdate: Triple<String, AccountLifecycleStatus, AccountDrainPolicy>? = null
        var savedPolicyFailback: FailbackPolicy? = null

        composeRule.setContent {
            val state by viewModel.uiState.collectAsState()
            AkortTheme {
                AccountsScreen(
                    state = state,
                    onBack = {},
                    onUpdateAccountStatus = { harnessId, accountId, status, drainPolicy ->
                        statusUpdate = Triple(accountId, status, drainPolicy)
                        viewModel.updateAccountStatus(harnessId, accountId, status, drainPolicy)
                    },
                    onSaveFallbackPolicy = { policy ->
                        savedPolicyFailback = policy.failbackPolicy
                        viewModel.saveFallbackPolicy(policy)
                    },
                    actions = AccountsActions.from(viewModel).copy(
                        onSetSourceEnabled = { id, enabled ->
                            toggledSource = id to enabled
                            viewModel.setAccountSourceEnabled(id, enabled)
                        }
                    )
                )
            }
        }

        // Verify 5h and 7d quota bars and cooldown pill render
        composeRule.onNodeWithTag("accounts.list").performScrollToNode(hasTestTag("account_source.card.src-claude-team"))
        composeRule.onNodeWithTag("account_source.card.src-claude-team").assertIsDisplayed()
        composeRule.onNodeWithTag("account_source.quota_5h.src-claude-team").assertIsDisplayed()
        composeRule.onNodeWithTag("account_source.quota_7d.src-claude-team").assertIsDisplayed()
        composeRule.onNodeWithTag("accounts.list").performScrollToNode(hasTestTag("account_source.card.src-opencode-studio"))
        composeRule.onNodeWithTag("account_source.cooldown.src-opencode-studio")
            .assertIsDisplayed()

        // Toggle source enabled state
        composeRule.onNodeWithTag("accounts.list").performScrollToNode(hasTestTag("account_source.card.src-claude-team"))
        composeRule.onNodeWithTag("account_source.enable.src-claude-team")
            .performClick()
        composeRule.waitForIdle()
        assertEquals("src-claude-team" to false, toggledSource)

        // Force-migrate requires confirmation dialog (pre-confirm is a no-op)
        composeRule.onNodeWithTag("account.force_migrate.acct-claude-team")
            .performClick()
        composeRule.waitForIdle()
        assertNull(statusUpdate)
        composeRule.onNodeWithTag("account.force_migrate_confirm").performClick()
        composeRule.waitForIdle()
        assertEquals(
            Triple("acct-claude-team", AccountLifecycleStatus.Disconnected, AccountDrainPolicy.ForceMigratePins),
            statusUpdate
        )

        // Fallback policy editor updates failback mode and saves
        composeRule.onNodeWithTag("accounts.list")
            .performScrollToNode(hasTestTag("failback.option.${FailbackPolicy.Manual.name}"))
        composeRule.onNodeWithTag("failback.option.${FailbackPolicy.Manual.name}")
            .performClick()
        composeRule.onNodeWithTag("accounts.list")
            .performScrollToNode(hasTestTag("fallback.save.button"))
        composeRule.onNodeWithTag("fallback.save.button")
            .performClick()
        composeRule.waitForIdle()
        assertEquals(FailbackPolicy.Manual, savedPolicyFailback)
    }

    @Test
    fun settings3ModeConnectQrPairingRoiDocsAndUpdatesWork() = runBlocking {
        val client = ShadowAkortMobileClient()
        val viewModel = AkortMobileViewModel(client)
        viewModel.bootstrap()

        // Verify 3-mode connect + QR pairing + reverse states at bridge layer
        val qrPending = client.beginPairingQr("akort://pair?env=env-lab&token=123", "lab.local:443")
        assertNotNull(qrPending)
        assertTrue(client.rejectPairing(qrPending!!.pendingId))

        val typedPending = client.beginPairingTyped("lab.local:443", "ABCD-1234")
        assertNotNull(typedPending)
        val paired = client.confirmPairing(typedPending!!.pendingId)
        assertNotNull(paired)

        val relayEnabled = client.enableCoordination(paired!!.envId, "https://relay.akort.example")
        assertEquals("https://relay.akort.example", relayEnabled?.coordinationUrl)
        assertNull(client.enableDirectPublic(paired.envId, "pub.akort.example:443", listOf("203.0.113.0/24"), riskAcknowledged = false))
        val tunnelEnabled = client.enableDirectPublic(paired.envId, "pub.akort.example:443", listOf("203.0.113.0/24"), riskAcknowledged = true)
        assertEquals("pub.akort.example:443", tunnelEnabled?.publicEndpoint)
        val reorderedModes = client.setRouteOrder(paired.envId, listOf(RouteMode.DirectPublic, RouteMode.Coordination, RouteMode.Direct))
        assertEquals(RouteMode.DirectPublic, reorderedModes?.order?.first())
        assertNull(client.disableDirectPublic(paired.envId)?.publicEndpoint)
        assertNull(client.disableCoordination(paired.envId)?.coordinationUrl)
        assertTrue(client.forgetHost(paired.envId))
        assertFalse(client.fetchPairedHosts().any { it.envId == paired.envId })

        // Verify Docs TOC/Body and Update check -> stage -> apply -> cancel reverse cycle
        val tocResult = client.readDoc("Atlas", "doc-bridge-overview", tocOnly = true)
        assertTrue(tocResult?.content is DocContent.Toc)
        val bodyResult = client.readDoc("Atlas", "doc-bridge-overview", tocOnly = false)
        assertTrue(bodyResult?.content is DocContent.Body)

        val checked = client.checkForUpdate()
        assertEquals(UpdatePhase.Available, checked?.phase)
        val staged = client.stageUpdate("1.0.1")
        assertEquals(UpdatePhase.Staged, staged?.phase)
        val applying = client.applyUpdate("1.0.1", UpdateApplyTarget.Daemon, UpdateDrainMode.WaitActiveTurns, 90)
        assertEquals(UpdatePhase.Applying, applying?.phase)
        val cancelled = client.cancelUpdate("1.0.1")
        assertEquals(UpdatePhase.Idle, cancelled?.phase)
        val policySaved = client.saveUpdatePolicy(
            UpdatePolicyRecord(autoCheck = false, autoStage = true, channel = UpdateChannel.Beta, drainGraceSecs = 60)
        )
        assertEquals(UpdateChannel.Beta, policySaved?.policy?.channel)

        // Verify Compose UI flows for QR pairing dialog, Tunnel CIDR+risk gate, Forget confirmation, ROI, Docs, and Updates
        var qrBeginArgs: Pair<String, String>? = null
        var tunnelEnableArgs: Triple<String, String, List<String>>? = null
        var forgottenEnvId: String? = null
        var appliedUpdateVersion: String? = null

        composeRule.setContent {
            val state by viewModel.uiState.collectAsState()
            AkortTheme {
                SettingsScreen(
                    state = state,
                    onOpenAccounts = {},
                    actions = SettingsActions.from(viewModel).copy(
                        onBeginPairingQr = { qr, addr ->
                            qrBeginArgs = qr to addr
                            viewModel.beginPairingQr(qr, addr)
                        },
                        onEnableDirectPublic = { envId, endpoint, cidrs, ack ->
                            if (ack) tunnelEnableArgs = Triple(envId, endpoint, cidrs)
                            viewModel.enableDirectPublic(envId, endpoint, cidrs, ack)
                        },
                        onForgetHost = { envId ->
                            forgottenEnvId = envId
                            viewModel.forgetHost(envId)
                        },
                        onApplyUpdate = { version, target, drain, grace ->
                            appliedUpdateVersion = version
                            viewModel.applyUpdate(version, target, drain, grace)
                        }
                    )
                )
            }
        }

        // Open QR pairing dialog and submit
        composeRule.onNodeWithTag("settings.pair_machine.button").performClick()
        composeRule.onNodeWithTag("settings.pair.mode.qr").performClick()
        composeRule.onNodeWithTag("settings.pair.qr_input").performTextInput("akort://pair?env=env-qr")
        composeRule.onNodeWithTag("settings.pair.address_input").performTextInput("qr-host.local:443")
        composeRule.onNodeWithTag("settings.pair.submit").assertIsEnabled().performClick()
        composeRule.waitForIdle()
        assertEquals("akort://pair?env=env-qr" to "qr-host.local:443", qrBeginArgs)

        // Tunnel dialog blocks submit until endpoint, >=1 CIDR, and risk checkbox are all set; warns on 0.0.0.0/0
        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.host.env-studio"))
        composeRule.onNodeWithTag("settings.host.enable_tunnel.env-studio")
            .performClick()
        composeRule.onNodeWithTag("settings.tunnel.endpoint_input").performTextInput("tunnel.akort.example:443")
        composeRule.onNodeWithTag("settings.tunnel.risk_checkbox").performClick()
        composeRule.onNodeWithTag("settings.tunnel.confirm").assertIsNotEnabled()
        composeRule.onNodeWithTag("settings.tunnel.cidrs_input").performTextInput("0.0.0.0/0")
        composeRule.onNodeWithTag("settings.tunnel.any_cidr_warning").assertIsDisplayed()
        composeRule.onNodeWithTag("settings.tunnel.cidrs_input").performTextReplacement("203.0.113.0/24")
        composeRule.onNodeWithTag("settings.tunnel.confirm").assertIsEnabled().performClick()
        composeRule.waitForIdle()
        assertEquals(Triple("env-studio", "tunnel.akort.example:443", listOf("203.0.113.0/24")), tunnelEnableArgs)

        // Forget host requires confirmation dialog (pre-confirm is a no-op)
        composeRule.onNodeWithTag("settings.host.forget.env-studio").performClick()
        composeRule.waitForIdle()
        assertNull(forgottenEnvId)
        composeRule.onNodeWithTag("settings.host.forget_confirm").performClick()
        composeRule.waitForIdle()
        assertEquals("env-studio", forgottenEnvId)

        // Retired intents notice renders cleanly for env-north
        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.host.env-north"))
        composeRule.onNodeWithTag("settings.host.retired.env-north").assertIsDisplayed()

        // ROI usage, Docs map, and Daemon updates sections render cleanly
        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.roi.section"))
        composeRule.onNodeWithTag("settings.roi.efficiency").assertIsDisplayed()
        composeRule.onNodeWithTag("settings.roi.mission.mission-atlas").assertIsDisplayed()

        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.docs.section"))
        composeRule.onNodeWithTag("settings.docs.stale_banner").assertIsDisplayed()
        composeRule.onNodeWithTag("settings.docs.kinds")
            .performScrollToNode(hasTestTag("settings.docs.kind.${DocKind.Invariant.name}"))
        composeRule.onNodeWithTag("settings.docs.kind.${DocKind.Invariant.name}").performClick()
        composeRule.onNodeWithTag("settings.docs.item.doc-artifact-caps").assertIsDisplayed()

        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.updates.section"))
        composeRule.onNodeWithTag("settings.updates.phase").assertIsDisplayed()
        composeRule.onNodeWithTag("settings.updates.check").assertIsEnabled().performClick()
        composeRule.waitForIdle()

        // Apply update requires confirmation dialog (pre-confirm is a no-op)
        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.updates.section"))
        composeRule.onNodeWithTag("settings.updates.apply").performClick()
        composeRule.waitForIdle()
        assertNull(appliedUpdateVersion)
        composeRule.onNodeWithTag("settings.updates.apply_confirm").performClick()
        composeRule.waitForIdle()
        assertEquals("1.0.1", appliedUpdateVersion)
    }

    @Test
    fun retiredIntentsFetchAndDiscardMatchFfiSemantics() = runBlocking {
        val client = ShadowAkortMobileClient()
        val viewModel = AkortMobileViewModel(client)
        viewModel.bootstrap()

        val fetched = client.fetchRetiredIntents("env-north")
        assertEquals(2, fetched.size)
        assertEquals(2, fetched.map { it.clientRequestId }.toSet().size)
        assertTrue(fetched.all { it.environmentId == "env-north" })

        val viewModelFetched = viewModel.fetchRetiredIntents("env-north")
        assertTrue(viewModelFetched.isSuccess)
        assertEquals(fetched.map { it.clientRequestId }, viewModelFetched.getOrThrow().map { it.clientRequestId })

        val emptyClient = object : AkortMobileClient by client {
            override suspend fun fetchRetiredIntents(envId: String): List<PendingOutboxItem> = emptyList()
        }
        val emptyViewModel = AkortMobileViewModel(emptyClient)
        val emptyResult = emptyViewModel.fetchRetiredIntents("env-north")
        assertTrue(emptyResult.isSuccess)
        assertTrue(emptyResult.getOrThrow().isEmpty())

        val failingClient = object : AkortMobileClient by client {
            override suspend fun fetchRetiredIntents(envId: String): List<PendingOutboxItem> =
                throw IllegalStateException("retired fetch failed")
        }
        val failingViewModel = AkortMobileViewModel(failingClient)
        val failedResult = failingViewModel.fetchRetiredIntents("env-north")
        assertTrue(failedResult.isFailure)
        assertEquals("retired fetch failed", failedResult.exceptionOrNull()?.message)
        assertEquals("retired fetch failed", failingViewModel.uiState.value.lastBridgeError)

        // Empty id list discards none, matching FFI semantics
        assertEquals(0, client.discardRetiredIntents("env-north", emptyList()))
        assertEquals(2, client.fetchRetiredIntents("env-north").size)
        assertTrue(client.fetchPairedHosts().first { it.envId == "env-north" }.retiredIntentCount > 0L)

        // Discarding the fetched ids removes them and zeroes the host counter
        val removed = client.discardRetiredIntents("env-north", fetched.map { it.clientRequestId })
        assertEquals(2, removed)
        assertTrue(client.fetchRetiredIntents("env-north").isEmpty())
        assertEquals(0L, client.fetchPairedHosts().first { it.envId == "env-north" }.retiredIntentCount)
    }

    @Test
    fun treeNodePlanNodeIdResolvesOnShadowData() = runBlocking {
        val client = ShadowAkortMobileClient()
        val viewModel = AkortMobileViewModel(client)
        viewModel.bootstrap()

        val nodes = viewModel.uiState.value.treeNodes
        assertEquals("node-map", nodes.first { it.id == "node-map" }.planNodeId)
        assertEquals("node-location", nodes.first { it.id == "node-location" }.planNodeId)
        assertNull(nodes.first { it.id == "node-socket" }.planNodeId)
    }

    @Test
    fun settingsRendersCleanEmptyStatesForRoiDocsAndUpdates() {
        val defaultState = AkortUiState()
        assertEquals(BackendMode.Grpc(""), defaultState.backendMode)
        assertFalse(defaultState.hasActiveSession)

        composeRule.setContent {
            AkortTheme {
                SettingsScreen(
                    state = defaultState,
                    onOpenAccounts = {}
                )
            }
        }

        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.hosts.empty"))
        composeRule.onNodeWithTag("settings.hosts.empty").assertIsDisplayed()
        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.devices.empty"))
        composeRule.onNodeWithTag("settings.devices.empty").assertIsDisplayed()
        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.roi.section"))
        composeRule.onNodeWithTag("settings.roi.empty").assertIsDisplayed()
        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.docs.section"))
        composeRule.onNodeWithTag("settings.docs.empty").assertIsDisplayed()
        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.updates.section"))
        composeRule.onNodeWithTag("settings.updates.empty").assertIsDisplayed()
    }

    @Test
    fun planPrScreenDisplaysAdoptionsGatesRoiNewMissionAndOutbox() = runBlocking {
        val client = ShadowAkortMobileClient()
        val viewModel = AkortMobileViewModel(client)
        viewModel.bootstrap()
        val rootThreadId = viewModel.uiState.value.missions.first().rootThreadId

        viewModel.setEnvironmentDisconnected(true)
        viewModel.queueMessageAsync(viewModel.typed(rootThreadId, "Queued plan verification"))
        val queuedItem = viewModel.uiState.value.pendingOutbox.single()
        viewModel.setEnvironmentDisconnected(false)

        var adoptedArgs: Pair<String, String>? = null
        var approvedGateNodeId: String? = null
        var refreshedRoiMissionId: String? = null
        var sentMissionArgs: Pair<String, String>? = null
        var editedOutboxArgs: Pair<String, String>? = null
        var cancelledOutboxId: String? = null
        var flushedOutbox = false
        var dismissedDeepLinkPr = false

        composeRule.setContent {
            val state by viewModel.uiState.collectAsState()
            AkortTheme {
                PlanPrScreen(
                    state = state.copy(activeDeepLinkPrId = if (dismissedDeepLinkPr) null else "92"),
                    actions = PlanPrActions.from(viewModel).copy(
                        onAdoptAgent = { nodeId, agentId ->
                            adoptedArgs = viewModel.textOf(nodeId) to viewModel.textOf(agentId)
                            viewModel.adoptTypedAgent(nodeId, agentId)
                        },
                        onApproveDesign = { nodeId, structuralRev, artifactRev, digest ->
                            approvedGateNodeId = nodeId
                            viewModel.approveDesign(nodeId, structuralRev, artifactRev, digest)
                        },
                        onRefreshMissionRoi = { missionId ->
                            refreshedRoiMissionId = missionId
                            viewModel.refreshMissionRoi(missionId)
                        },
                        onSendNewMission = { threadId, title, prompt ->
                            sentMissionArgs = threadId to "${viewModel.textOf(title)}: ${viewModel.textOf(prompt)}"
                            viewModel.sendNewMission(threadId, title, prompt)
                        },
                        onEditOutboxEntry = { id, body ->
                            editedOutboxArgs = id to viewModel.textOf(body)
                            viewModel.editOutboxEntry(id, body)
                        },
                        onCancelOutboxEntry = { id ->
                            cancelledOutboxId = id
                            viewModel.cancelOutboxEntry(id)
                        },
                        onFlushOutbox = {
                            flushedOutbox = true
                            viewModel.flushOutbox()
                        },
                        onClearDeepLinkPr = {
                            dismissedDeepLinkPr = true
                            viewModel.clearActiveDeepLinkPr()
                        }
                    )
                )
            }
        }

        // Deep-link PR banner dismisses cleanly
        composeRule.onNodeWithTag("plan_pr.deeplink_pr").assertIsDisplayed()
        composeRule.onNodeWithTag("plan_pr.deeplink_pr.dismiss").performClick()
        composeRule.waitForIdle()
        assertTrue(dismissedDeepLinkPr)

        // Plan adoptions render and Adopt agent dialog submits to ViewModel
        composeRule.onNodeWithTag("plan_pr.list")
            .performScrollToNode(hasTestTag("plan_pr.adoption.node-location.agent-location"))
        composeRule.onNodeWithTag("plan_pr.adoption.node-location.agent-location").assertIsDisplayed()
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.adopt.open"))
        composeRule.onNodeWithTag("plan_pr.adopt.open").performClick()
        composeRule.onNodeWithTag("plan_pr.adopt.node_input").performTextInput("node-cluster")
        composeRule.onNodeWithTag("plan_pr.adopt.agent_input").performTextInput("agent-cluster")
        composeRule.onNodeWithTag("plan_pr.adopt.submit").assertIsEnabled().performClick()
        composeRule.waitForIdle()
        assertEquals("node-cluster" to "agent-cluster", adoptedArgs)

        // Design gate Approve wires through ViewModel
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.gate.node-map"))
        composeRule.onNodeWithTag("plan_pr.gate.approve.node-map").assertIsEnabled().performClick()
        composeRule.waitForIdle()
        assertEquals("node-map", approvedGateNodeId)

        // Mission ROI summary renders and refreshes
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.roi.mission-atlas"))
        composeRule.onNodeWithTag("plan_pr.roi.refresh.mission-atlas").performClick()
        composeRule.waitForIdle()
        assertEquals("mission-atlas", refreshedRoiMissionId)

        // New Mission panel dispatches prompt via sendMessage
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.new_mission.panel"))
        composeRule.onNodeWithTag("plan_pr.new_mission.title_input").performTextInput("Telemetry check")
        composeRule.onNodeWithTag("plan_pr.new_mission.prompt_input").performTextInput("Verify frame latency")
        composeRule.onNodeWithTag("plan_pr.new_mission.send").assertIsEnabled().performClick()
        composeRule.waitForIdle()
        assertEquals(rootThreadId to "Telemetry check: Verify frame latency", sentMissionArgs)

        // Outbox Queue panel supports edit, confirm-gated cancel, and flush
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.outbox.panel"))
        composeRule.onNodeWithTag("plan_pr.outbox.count").assertTextContains("1 queued message")
        composeRule.onNodeWithTag("plan_pr.outbox.edit.${queuedItem.clientRequestId}").performClick()
        composeRule.onNodeWithTag("plan_pr.outbox.edit_input").performTextReplacement("Updated plan verification")
        composeRule.onNodeWithTag("plan_pr.outbox.edit_save").performClick()
        composeRule.waitForIdle()
        assertEquals(queuedItem.clientRequestId to "Updated plan verification", editedOutboxArgs)

        composeRule.onNodeWithTag("plan_pr.outbox.cancel.${queuedItem.clientRequestId}").performClick()
        composeRule.waitForIdle()
        assertNull(cancelledOutboxId)
        composeRule.onNodeWithTag("plan_pr.outbox.cancel_confirm").performClick()
        composeRule.waitForIdle()
        assertEquals(queuedItem.clientRequestId, cancelledOutboxId)

        viewModel.setEnvironmentDisconnected(true)
        viewModel.queueMessageAsync(viewModel.typed(rootThreadId, "Second queued plan message"))
        viewModel.setEnvironmentDisconnected(false)
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("plan_pr.outbox.flush").assertIsEnabled().performClick()
        composeRule.waitForIdle()
        assertTrue(flushedOutbox)
    }

    @Test
    fun planPrScreenEmptyNonShadowStateHasNoHardcodedAtlasData() {
        val emptyState = AkortUiState()
        assertEquals(BackendMode.Grpc(""), emptyState.backendMode)
        assertFalse(emptyState.backendMode is BackendMode.Shadow)

        composeRule.setContent {
            AkortTheme {
                PlanPrScreen(state = emptyState)
            }
        }

        composeRule.onNodeWithTag("plan_pr.missions_count").assertTextContains("0 active missions")
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.adoptions.empty"))
        composeRule.onNodeWithTag("plan_pr.adoptions.empty").assertIsDisplayed()
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.gates.empty"))
        composeRule.onNodeWithTag("plan_pr.gates.empty").assertIsDisplayed()
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.roi.empty"))
        composeRule.onNodeWithTag("plan_pr.roi.empty").assertIsDisplayed()
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.new_mission.panel"))
        composeRule.onNodeWithTag("plan_pr.new_mission.hosts_empty").assertIsDisplayed()
        composeRule.onNodeWithTag("plan_pr.new_mission.missions_empty").assertIsDisplayed()
        composeRule.onNodeWithTag("plan_pr.list").performScrollToNode(hasTestTag("plan_pr.outbox.empty"))
        composeRule.onNodeWithTag("plan_pr.outbox.empty").assertIsDisplayed()
        composeRule.onNodeWithText("Atlas", substring = true).assertDoesNotExist()
        composeRule.onNodeWithText("mission-atlas", substring = true).assertDoesNotExist()
    }

    @Test
    fun settingsRevokeDeviceAndNineCapabilityColumnsWork() = runBlocking<Unit> {
        val client = ShadowAkortMobileClient()
        val viewModel = AkortMobileViewModel(client)
        viewModel.bootstrap()

        var revokedDeviceId: String? = null
        var refreshedDevices = false

        composeRule.setContent {
            val state by viewModel.uiState.collectAsState()
            val nineColCaps = state.capabilities.map { row ->
                if (row.id == "local-v1" && row.fields.size == 8) {
                    row.copy(fields = row.fields + CapabilitySupport.Supported)
                } else {
                    row
                }
            }
            AkortTheme {
                SettingsScreen(
                    state = state.copy(capabilities = nineColCaps),
                    onOpenAccounts = {},
                    actions = SettingsActions.from(viewModel),
                    onRevokeDevice = { deviceId ->
                        revokedDeviceId = deviceId
                        viewModel.revokeDevice(deviceId)
                    },
                    onRefreshPairedDevices = {
                        refreshedDevices = true
                        viewModel.refreshPairedDevices()
                    }
                )
            }
        }

        // Paired devices section renders plural count and real confirmation-gated RevokeDevice
        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.devices.section"))
        composeRule.onNodeWithTag("settings.devices.count").assertTextContains("1 paired device")
        composeRule.onNodeWithTag("settings.devices.refresh").performClick()
        composeRule.waitForIdle()
        assertTrue(refreshedDevices)

        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.device.android-local"))
        composeRule.onNodeWithTag("settings.device.revoke.android-local").assertIsEnabled().performClick()
        composeRule.waitForIdle()
        assertNull(revokedDeviceId)
        composeRule.onNodeWithTag("settings.device.revoke_dialog").assertIsDisplayed()
        composeRule.onNodeWithTag("settings.device.revoke_confirm").performClick()
        composeRule.waitForIdle()
        assertEquals("android-local", revokedDeviceId)
        assertTrue(viewModel.uiState.value.pairedDevices.first { it.id == "android-local" }.revoked)

        // Revoking an unknown device reports a bridge error in SettingsErrorBanner
        viewModel.revokeDevice("device-missing")
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.error_banner"))
        composeRule.onNodeWithTag("settings.error_banner").assertIsDisplayed()

        // All 9 capability columns including Low memory (index 8) render
        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.capability.local-v1"))
        composeRule.onNodeWithTag("settings.capability.local-v1.col.8")
            .assertIsDisplayed()
            .assertTextContains("Low memory", substring = true)
            .assertTextContains("Supported", substring = true)

        composeRule.onNodeWithTag("settings.list").performScrollToNode(hasTestTag("settings.capability.claude"))
        composeRule.onNodeWithTag("settings.capability.claude.col.8")
            .assertIsDisplayed()
            .assertTextContains("Low memory", substring = true)
    }

    @Test
    fun appShellNavigatesToPlanPrTab() = runBlocking<Unit> {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()

        composeRule.setContent {
            AkortTheme {
                AkortAppShell(viewModel = viewModel)
            }
        }

        composeRule.onNodeWithTag("nav.plan_pr").assertIsDisplayed().performClick()
        composeRule.waitForIdle()
        composeRule.onNodeWithTag("plan_pr.list").assertIsDisplayed()
    }
}
