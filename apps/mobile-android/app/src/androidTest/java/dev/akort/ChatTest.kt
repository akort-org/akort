package dev.akort

import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.test.assertIsDisplayed
import androidx.compose.ui.test.assertIsEnabled
import androidx.compose.ui.test.assertIsNotEnabled
import androidx.compose.ui.test.hasTestTag
import androidx.compose.ui.test.junit4.createComposeRule
import androidx.compose.ui.test.onAllNodesWithTag
import androidx.compose.ui.test.onNodeWithTag
import androidx.compose.ui.test.performClick
import androidx.compose.ui.test.performScrollToNode
import androidx.compose.ui.test.performTextInput
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.AttachmentRecord
import dev.akort.bridge.DesignGateState
import dev.akort.bridge.DraftKeys
import dev.akort.bridge.MAX_MOBILE_ARTIFACT_BYTES
import dev.akort.bridge.ShadowAkortMobileClient
import dev.akort.bridge.sha256Hex
import dev.akort.theme.AkortTheme
import dev.akort.ui.MissionsScreen
import dev.akort.ui.ThreadScreen
import dev.akort.ui.TreeOutlineScreen
import dev.akort.ui.chat.AttachmentValidationResult
import dev.akort.ui.chat.DesignPreviewCard
import dev.akort.ui.chat.FileLineRef
import dev.akort.ui.chat.InertMediaGuard
import dev.akort.ui.chat.MediaAccessPolicy
import dev.akort.ui.chat.MediaBlockReason
import dev.akort.ui.chat.TranscriptBlock
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test

class ChatTest {
    @get:Rule
    val composeTestRule = createComposeRule()

    @Test
    fun inertMediaGuardEnforcesDefaultDenyAndByteAndPixelCaps() {
        val policy = InertMediaGuard.INERT_DEFAULT_POLICY
        assertFalse(policy.scriptExecutionAllowed)
        assertFalse(policy.networkAccessAllowed)
        assertFalse(policy.fileUriAccessAllowed)
        assertFalse(policy.appBridgeAccessAllowed)

        val validPng = AttachmentRecord(
            id = "att-valid-png",
            mediaType = "image/png",
            byteSize = 184_320L,
            sha256 = sha256Hex(ByteArray(32) { it.toByte() }),
            name = "replay-diff.png",
            width = 1280,
            height = 720,
            artifactId = "artifact-valid-01"
        )

        val nonInertPolicies = listOf(
            MediaAccessPolicy(scriptExecutionAllowed = true),
            MediaAccessPolicy(networkAccessAllowed = true),
            MediaAccessPolicy(fileUriAccessAllowed = true),
            MediaAccessPolicy(appBridgeAccessAllowed = true)
        )
        nonInertPolicies.forEach { unsafePolicy ->
            assertEquals(
                AttachmentValidationResult.Blocked(MediaBlockReason.ForbiddenUriScheme),
                InertMediaGuard.validateAttachment(validPng, unsafePolicy)
            )
        }

        assertEquals(
            AttachmentValidationResult.Blocked(MediaBlockReason.MissingArtifactId),
            InertMediaGuard.validateAttachment(validPng.copy(artifactId = null))
        )
        assertEquals(
            AttachmentValidationResult.Blocked(MediaBlockReason.MissingDigest),
            InertMediaGuard.validateAttachment(validPng.copy(sha256 = "   "))
        )
        assertEquals(
            AttachmentValidationResult.Blocked(MediaBlockReason.UnsupportedMediaType),
            InertMediaGuard.validateAttachment(validPng.copy(mediaType = "application/octet-stream"))
        )
        assertEquals(
            AttachmentValidationResult.Blocked(MediaBlockReason.ExceedsByteCap),
            InertMediaGuard.validateAttachment(validPng.copy(byteSize = InertMediaGuard.MAX_INLINE_IMAGE_BYTES + 1L))
        )
        assertEquals(
            AttachmentValidationResult.Blocked(MediaBlockReason.ExceedsPixelCap),
            InertMediaGuard.validateAttachment(validPng.copy(width = InertMediaGuard.MAX_IMAGE_DIMENSION_PX + 1, height = 100))
        )
        assertFalse(InertMediaGuard.validateDecodedImageBounds(4097, 100))
        assertFalse(InertMediaGuard.validateDecodedImageBounds(0, 100))
        assertTrue(InertMediaGuard.validateDecodedImageBounds(4096, 4096))

        assertEquals(
            AttachmentValidationResult.AllowedImage(InertMediaGuard.MAX_INLINE_IMAGE_BYTES),
            InertMediaGuard.validateAttachment(validPng)
        )

        val htmlAttachment = validPng.copy(
            id = "att-html",
            mediaType = "text/html",
            byteSize = 4_096L,
            width = null,
            height = null
        )
        assertEquals(
            AttachmentValidationResult.InertHtmlSandboxed(InertMediaGuard.MAX_TEXT_PREVIEW_BYTES),
            InertMediaGuard.validateAttachment(htmlAttachment)
        )
        assertEquals(
            AttachmentValidationResult.InertHtmlSandboxed(InertMediaGuard.MAX_TEXT_PREVIEW_BYTES),
            InertMediaGuard.validateAttachment(htmlAttachment.copy(mediaType = "image/svg+xml"))
        )
        assertEquals(
            AttachmentValidationResult.Blocked(MediaBlockReason.ExceedsByteCap),
            InertMediaGuard.validateAttachment(htmlAttachment.copy(byteSize = InertMediaGuard.MAX_TEXT_PREVIEW_BYTES + 1L))
        )

        val sanitized = InertMediaGuard.sanitizeInertHtmlToPlainText(
            "<script>alert(1)</script><iframe src='https://evil.example'></iframe>" +
                "<a href='javascript:steal()' onclick='steal()'>Safe text</a>"
        )
        assertFalse(sanitized.contains("<script", ignoreCase = true))
        assertFalse(sanitized.contains("alert(1)", ignoreCase = true))
        assertFalse(sanitized.contains("<iframe", ignoreCase = true))
        assertFalse(sanitized.contains("javascript:", ignoreCase = true))
        assertFalse(sanitized.contains("onclick", ignoreCase = true))
        assertTrue(sanitized.contains("Safe text"))

        listOf(
            "http://example.com/img.png",
            "https://example.com/img.png",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<h1>x</h1>",
            "content://dev.akort.provider/secret"
        ).forEach { uri ->
            assertFalse("URI should be blocked: $uri", InertMediaGuard.isSafeExternalUri(uri))
        }

        val markdown = """
            ## Summary
            Check apps/mobile-android/ThreadScreen.kt:80 for streaming layout.
            - First item
            - Second item
            | ColA | ColB |
            | --- | --- |
            | v1 | v2 |
            ```kotlin
            val x = 1
            ```
            ```diff
            -old
            +new
            ```
        """.trimIndent()
        val blocks = InertMediaGuard.parseTranscriptBlocks(markdown)
        assertTrue(blocks.any { it is TranscriptBlock.Heading && it.level == 2 && it.text == "Summary" })
        assertTrue(blocks.any { it is TranscriptBlock.BulletList && it.items.size == 2 })
        assertTrue(blocks.any { it is TranscriptBlock.TableBlock && it.headers == listOf("ColA", "ColB") })
        assertTrue(blocks.any { it is TranscriptBlock.CodeBlock && it.language == "kotlin" })
        assertTrue(blocks.any { it is TranscriptBlock.DiffBlock && it.lines.contains("+new") })

        val refs = InertMediaGuard.extractFileLineRefs(markdown)
        assertTrue(refs.contains(FileLineRef("apps/mobile-android/ThreadScreen.kt", 80)))
    }

    @Test
    fun authorizedArtifactFetchThroughBridgeEnforcesDigestAndByteCap() = runBlocking {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        viewModel.bootstrap()

        val messages = viewModel.uiState.value.messagesByThread["thread-atlas-root"].orEmpty()
        val attachment = messages.flatMap { it.attachments }.firstOrNull { it.id == "att-replay-01" }
        assertNotNull(attachment)
        val att = attachment!!
        val artifactId = att.artifactId!!

        val ok = viewModel.fetchArtifact(artifactId, att.sha256, InertMediaGuard.MAX_INLINE_IMAGE_BYTES)
        assertTrue(ok.isSuccess)
        val payload = ok.getOrThrow()
        assertEquals(att.sha256, payload.sha256)
        assertEquals(att.byteSize, payload.totalBytes)

        val badDigest = viewModel.fetchArtifact(artifactId, "0".repeat(64), InertMediaGuard.MAX_INLINE_IMAGE_BYTES)
        assertTrue(badDigest.isFailure)

        val tooSmallCap = viewModel.fetchArtifact(artifactId, att.sha256, 128L)
        assertTrue(tooSmallCap.isFailure)

        val tooLargeCap = viewModel.fetchArtifact(artifactId, att.sha256, MAX_MOBILE_ARTIFACT_BYTES + 1L)
        assertTrue(tooLargeCap.isFailure)

        viewModel.setEnvironmentDisconnected(true)
        val offlineResult = viewModel.fetchArtifact(artifactId, att.sha256, InertMediaGuard.MAX_INLINE_IMAGE_BYTES)
        assertTrue(offlineResult.isFailure)
    }

    @Test
    fun threadScreenRendersStreamingTranscriptAttachmentsAndHandoffNotice() {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        runBlocking { viewModel.bootstrap() }
        val mission = viewModel.uiState.value.missions.first()

        composeTestRule.setContent {
            val state by viewModel.uiState.collectAsState()
            AkortTheme {
                ThreadScreen(
                    state = state,
                    mission = mission,
                    onBack = {},
                    onDraftChange = { token, text -> viewModel.updateDraft(token, text) },
                    onQueueMessage = { token -> viewModel.queueMessage(token) },
                    onResumeAll = { viewModel.resumeAllUnresolvedLeads() },
                    onDismissRecovery = { viewModel.dismissRecoveryBanner() },
                    onFetchArtifact = { id, digest, maxBytes ->
                        viewModel.fetchArtifact(id, digest, maxBytes)
                    }
                )
            }
        }

        composeTestRule.onNodeWithTag("thread.transcript").assertIsDisplayed()
        composeTestRule.onNodeWithTag("thread.transcript").performScrollToNode(hasTestTag("thread.msg.msg-1"))
        composeTestRule.onNodeWithTag("thread.msg.msg-1").assertIsDisplayed()

        composeTestRule.onNodeWithTag("thread.transcript").performScrollToNode(hasTestTag("thread.msg.msg-4"))
        composeTestRule.onNodeWithTag("thread.msg.msg-4").assertIsDisplayed()
        composeTestRule.onNodeWithTag("media.card.att-replay-01").assertIsDisplayed()
        composeTestRule.onNodeWithTag("media.card.att-frame-log-02").assertIsDisplayed()
        assertTrue(composeTestRule.onAllNodesWithTag("handoff.card.13").fetchSemanticsNodes().isNotEmpty())
        assertTrue(composeTestRule.onAllNodesWithTag("handoff.reason.QUOTA").fetchSemanticsNodes().isNotEmpty())

        composeTestRule.onNodeWithTag("thread.filters").performScrollToNode(hasTestTag("thread.filter.handoffs"))
        composeTestRule.onNodeWithTag("thread.filter.handoffs").performClick()
        composeTestRule.onNodeWithTag("thread.msg.msg-4").assertIsDisplayed()
        assertEquals(0, composeTestRule.onAllNodesWithTag("thread.msg.msg-1").fetchSemanticsNodes().size)

        composeTestRule.onNodeWithTag("thread.filters").performScrollToNode(hasTestTag("thread.filter.decisions"))
        composeTestRule.onNodeWithTag("thread.filter.decisions").performClick()
        composeTestRule.onNodeWithTag("thread.msg.msg-1").assertIsDisplayed()

        viewModel.setEnvironmentDisconnected(true)
        composeTestRule.waitForIdle()
        composeTestRule.onNodeWithTag("thread.composer.queue").assertIsDisplayed()
    }

    @Test
    fun designPreviewCardApproveReviseAndWaiveWiredToBridge() {
        val client = ShadowAkortMobileClient()
        val viewModel = AkortMobileViewModel(client)
        runBlocking { viewModel.bootstrap() }

        var isOffline by mutableStateOf(false)
        var wireHandlers by mutableStateOf(true)

        composeTestRule.setContent {
            val state by viewModel.uiState.collectAsState()
            val gate = state.designGates.first { it.nodeId == "node-map" }
            AkortTheme {
                DesignPreviewCard(
                    gate = gate,
                    isOffline = isOffline,
                    feedback = state.composerDraft(DraftKeys.reviseFeedback("node-map")),
                    waiveReason = state.composerDraft(DraftKeys.waiveReason("node-map")),
                    onDraftChange = viewModel::updateDraft,
                    onApprove = if (wireHandlers) {
                        { nodeId, structuralRev, artifactRev, digest ->
                            viewModel.approveDesign(nodeId, structuralRev, artifactRev, digest)
                        }
                    } else {
                        null
                    },
                    onRevise = if (wireHandlers) {
                        { nodeId, structuralRev, artifactRev, feedback ->
                            viewModel.reviseDesign(nodeId, structuralRev, artifactRev, feedback)
                        }
                    } else {
                        null
                    },
                    onWaive = if (wireHandlers) {
                        { nodeId, structuralRev, reason ->
                            viewModel.waiveDesignGate(nodeId, structuralRev, reason)
                        }
                    } else {
                        null
                    }
                )
            }
        }

        composeTestRule.onNodeWithTag("design.preview.card.node-map").assertIsDisplayed()
        composeTestRule.onNodeWithTag("design.preview.approve.node-map").assertIsDisplayed().assertIsEnabled()
        composeTestRule.onNodeWithTag("design.preview.revise.node-map").assertIsDisplayed().assertIsEnabled()
        composeTestRule.onNodeWithTag("design.preview.waive.node-map").assertIsDisplayed().assertIsEnabled()

        composeTestRule.onNodeWithTag("design.preview.revise.node-map").performClick()
        composeTestRule.onNodeWithTag("design.preview.revise.input.node-map").performTextInput("Tighten map cluster legend")
        composeTestRule.onNodeWithTag("design.preview.revise.submit.node-map").performClick()
        composeTestRule.waitUntil(timeoutMillis = 3_000L) {
            viewModel.uiState.value.designGates.first { it.nodeId == "node-map" }.state == DesignGateState.Revise
        }

        composeTestRule.onNodeWithTag("design.preview.approve.node-map").performClick()
        composeTestRule.waitUntil(timeoutMillis = 3_000L) {
            viewModel.uiState.value.designGates.first { it.nodeId == "node-map" }.state == DesignGateState.Approved
        }

        composeTestRule.onNodeWithTag("design.preview.waive.node-map").performClick()
        composeTestRule.onNodeWithTag("design.preview.waive.input.node-map").performTextInput("Hotfix lane waiver")
        composeTestRule.onNodeWithTag("design.preview.waive.submit.node-map").performClick()
        composeTestRule.waitUntil(timeoutMillis = 3_000L) {
            viewModel.uiState.value.designGates.first { it.nodeId == "node-map" }.state == DesignGateState.Waived
        }

        isOffline = true
        composeTestRule.waitForIdle()
        composeTestRule.onNodeWithTag("design.preview.approve.node-map").assertIsNotEnabled()
        composeTestRule.onNodeWithTag("design.preview.revise.node-map").assertIsNotEnabled()
        composeTestRule.onNodeWithTag("design.preview.waive.node-map").assertIsNotEnabled()

        isOffline = false
        wireHandlers = false
        composeTestRule.waitForIdle()
        composeTestRule.onNodeWithTag("design.preview.approve.node-map").assertIsNotEnabled()
        composeTestRule.onNodeWithTag("design.preview.revise.node-map").assertIsNotEnabled()
        composeTestRule.onNodeWithTag("design.preview.waive.node-map").assertIsNotEnabled()
    }

    @Test
    fun missionsAndTreeOutlineShowHandoffNoticesAndLaneInspection() {
        val viewModel = AkortMobileViewModel(ShadowAkortMobileClient())
        runBlocking { viewModel.bootstrap() }

        var showTree by mutableStateOf(false)
        var openedThread: String? = null

        composeTestRule.setContent {
            val state by viewModel.uiState.collectAsState()
            AkortTheme {
                if (!showTree) {
                    MissionsScreen(
                        state = state,
                        onOpenMission = {},
                        onOpenNeedsYou = {},
                        onResumeAll = {},
                        onDismissRecovery = {},
                        onOpenTree = { showTree = true }
                    )
                } else {
                    TreeOutlineScreen(
                        state = state,
                        onOpenThread = {},
                        onDraftChange = viewModel::updateDraft,
                        onOpenNodeThread = { openedThread = it.threadId },
                        onInspectLane = { nodeId -> viewModel.inspectLane(nodeId) },
                        onApproveDesign = { nodeId, sr, ar, digest ->
                            viewModel.approveDesign(nodeId, sr, ar, digest)
                        },
                        onReviseDesign = { nodeId, sr, ar, feedback ->
                            viewModel.reviseDesign(nodeId, sr, ar, feedback)
                        },
                        onWaiveDesignGate = { nodeId, sr, reason ->
                            viewModel.waiveDesignGate(nodeId, sr, reason)
                        }
                    )
                }
            }
        }

        composeTestRule.onNodeWithTag("mission.row.mission-atlas").assertIsDisplayed()
        composeTestRule.onNodeWithTag("mission.handoff.mission-atlas", useUnmergedTree = true).assertIsDisplayed()
        composeTestRule.onNodeWithTag("mission.designs.mission-atlas", useUnmergedTree = true).assertIsDisplayed()

        composeTestRule.onNodeWithTag("mission.open_tree.mission-atlas").performClick()
        composeTestRule.waitForIdle()

        composeTestRule.onNodeWithTag("tree.row.node-root").assertIsDisplayed()
        composeTestRule.onNodeWithTag("tree.handoff.node-root", useUnmergedTree = true).assertIsDisplayed()
        composeTestRule.onNodeWithTag("tree.row.node-map").assertIsDisplayed()
        composeTestRule.onNodeWithTag("tree.design.node-map", useUnmergedTree = true).assertIsDisplayed()

        composeTestRule.onNodeWithTag("tree.row.node-map").performClick()
        composeTestRule.waitForIdle()
        composeTestRule.onNodeWithTag("tree.agent.sheet").assertIsDisplayed()
        composeTestRule.onNodeWithTag("tree.lane.inspection").assertIsDisplayed()
        composeTestRule.onNodeWithTag("design.preview.card.node-map").assertIsDisplayed()

        composeTestRule.onNodeWithTag("tree.sheet.thread").performClick()
        assertEquals("thread-map", openedThread)

        composeTestRule.onNodeWithTag("tree.sheet.close").performClick()
        composeTestRule.onNodeWithTag("tree.list").performScrollToNode(hasTestTag("tree.row.node-deep-verify"))
        composeTestRule.onNodeWithTag("tree.row.node-deep-verify").performClick()
        composeTestRule.waitForIdle()
        composeTestRule.onNodeWithTag("tree.breadcrumb").assertIsDisplayed()
    }
}
