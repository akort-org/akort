package dev.akort.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.AkortUiState
import dev.akort.bridge.ArtifactBytesResult
import dev.akort.bridge.DesignGateRecord
import dev.akort.bridge.DesignGateState
import dev.akort.bridge.ComposerDraft
import dev.akort.bridge.DraftKeys
import dev.akort.bridge.DraftToken
import dev.akort.bridge.MissionRow
import dev.akort.bridge.PendingOutboxItem
import dev.akort.bridge.ThreadMessage
import dev.akort.theme.AgentState
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens
import dev.akort.ui.chat.DesignPreviewCard
import dev.akort.ui.chat.HandoffNoticeCard
import dev.akort.ui.chat.InertAttachmentList
import dev.akort.ui.chat.TranscriptRichBody
import dev.akort.ui.inbox.OutboxSendErrorNotice
import dev.akort.ui.inbox.RefusedOutboxNotice
import kotlinx.coroutines.launch

private enum class ThreadFilter(val labelRes: Int) {
    Latest(R.string.thread_jump_latest),
    Decisions(R.string.thread_jump_decisions),
    Errors(R.string.thread_jump_errors),
    Handoffs(R.string.thread_jump_handoffs),
    Designs(R.string.thread_jump_designs)
}

@Composable
fun ThreadScreen(
    state: AkortUiState,
    mission: MissionRow,
    onBack: () -> Unit,
    onDraftChange: (DraftToken, String) -> Unit,
    onQueueMessage: (DraftToken) -> Unit,
    onResumeAll: () -> Unit,
    onDismissRecovery: () -> Unit,
    threadId: String = mission.rootThreadId,
    onFetchArtifact: (suspend (artifactId: String, expectedSha256: String, maxBytes: Long) -> Result<ArtifactBytesResult>)? = null,
    onOpenSubtree: ((nodeId: String) -> Unit)? = null,
    onApproveDesign: ((nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, contentDigest: String) -> Unit)? = null,
    onReviseDesign: ((nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, feedback: DraftToken) -> Unit)? = null,
    onWaiveDesignGate: ((nodeId: String, reviewedStructuralRevision: Long, reason: DraftToken) -> Unit)? = null,
    onRefreshDesignGate: ((nodeId: String) -> Unit)? = null,
    onCancelOutboxEntry: ((clientRequestId: String) -> Unit)? = null,
    onEditOutboxEntry: ((clientRequestId: String, newBody: DraftToken) -> Unit)? = null,
    onFlushOutbox: (() -> Unit)? = null,
    onOpenThreadLifecycle: ((threadId: String) -> Unit)? = null,
    onCloseThreadLifecycle: ((threadId: String) -> Unit)? = null,
    onDiscardDrafts: ((List<DraftToken>) -> Unit)? = null,
    onSendMessage: ((DraftToken) -> Unit)? = null,
    onSteerAgent: ((agentId: String, draft: DraftToken) -> Unit)? = null,
    onStopAgent: ((agentId: String) -> Unit)? = null,
    onPauseMission: ((missionId: String) -> Unit)? = null,
    onResumeMission: ((missionId: String) -> Unit)? = null
) {
    DisposableEffect(threadId) {
        onOpenThreadLifecycle?.invoke(threadId)
        onDispose { onCloseThreadLifecycle?.invoke(threadId) }
    }

    var activeFilter by rememberSaveable { mutableStateOf(ThreadFilter.Latest) }
    var editingOutboxId by rememberSaveable(state.composerEnvironmentId) { mutableStateOf<String?>(null) }
    var dismissedBridgeError by rememberSaveable { mutableStateOf<String?>(null) }

    val transcriptState = rememberLazyListState()
    val scope = rememberCoroutineScope()
    val draft = state.composerDraft(threadId)
    val allMessages = remember(state.messagesByThread[threadId]) {
        state.messagesByThread[threadId].orEmpty()
            .sortedBy { if (it.ordinal > 0L) it.ordinal else Long.MAX_VALUE }
    }
    val latestHandoff = allMessages.lastOrNull { it.handoff != null }?.handoff
    val visibleMessages = when (activeFilter) {
        ThreadFilter.Latest -> allMessages
        ThreadFilter.Decisions -> allMessages.filter { it.isDecision }
        ThreadFilter.Errors -> allMessages.filter { it.isError }
        ThreadFilter.Handoffs -> allMessages.filter { it.handoff != null }
        ThreadFilter.Designs -> emptyList()
    }
    val missionDesignGates = state.designGates.filter { it.missionId == mission.id || it.missionId == null }
    val pendingDesignGates = missionDesignGates.filter { it.state == DesignGateState.Pending }
    val pendingForThread = state.pendingOutbox.filter { it.threadId == threadId }
    val activeReadGrants = state.threadReadGrants.count { it.threadId == threadId && it.revokedAtMs == null }
    val targetAgentId = state.treeNodes.firstOrNull { it.threadId == threadId }?.id
        ?: mission.rootAgentId.takeIf { it.isNotBlank() }
        ?: state.treeNodes.firstOrNull { it.missionId == mission.id && it.parentId == null }?.id

    val isAtLatest by remember {
        derivedStateOf {
            val info = transcriptState.layoutInfo
            val lastVisible = info.visibleItemsInfo.lastOrNull()?.index ?: -1
            info.totalItemsCount == 0 || lastVisible >= info.totalItemsCount - 2
        }
    }
    val latestItemCount = (if (latestHandoff != null) 1 else 0) +
        visibleMessages.size +
        pendingDesignGates.size +
        pendingForThread.size +
        (if (pendingForThread.isNotEmpty() && !state.isEnvironmentDisconnected && onFlushOutbox != null) 1 else 0) +
        (if (visibleMessages.isEmpty()) 1 else 0)

    LaunchedEffect(allMessages.size) {
        if (activeFilter == ThreadFilter.Latest && allMessages.isNotEmpty() && isAtLatest) {
            transcriptState.animateScrollToItem((latestItemCount - 1).coerceAtLeast(0))
        }
    }

    val statusRes = when {
        state.isEnvironmentDisconnected -> R.string.thread_status_offline
        mission.isPaused -> R.string.thread_paused_badge
        mission.state == AgentState.Running -> R.string.thread_status_streaming
        else -> R.string.thread_status_live
    }
    val statusColor = when {
        state.isEnvironmentDisconnected -> AkortColors.Danger
        mission.isPaused -> AkortColors.StateStopped
        mission.state == AgentState.Running -> AkortColors.StateRunning
        else -> AkortColors.StateDone
    }
    val bridgeError = state.lastBridgeError

    Column(
        modifier = Modifier
            .fillMaxSize()
            .background(AkortColors.Bg)
            .imePadding()
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(min = AkortDimens.TopAppContentHeight)
                .background(AkortColors.Nav)
                .padding(horizontal = 8.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            IconButton(
                onClick = onBack,
                modifier = Modifier.testTag("thread.back")
            ) {
                Icon(
                    Icons.AutoMirrored.Outlined.ArrowBack,
                    contentDescription = stringResource(R.string.thread_back_cd),
                    tint = AkortColors.Ink
                )
            }
            Column(
                modifier = Modifier.weight(1f),
                verticalArrangement = Arrangement.spacedBy(2.dp)
            ) {
                Text(
                    text = mission.title,
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis
                )
                Text(
                    text = mission.hostBadge,
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis
                )
            }
            Text(
                text = stringResource(statusRes),
                style = MaterialTheme.typography.labelMedium,
                color = statusColor,
                modifier = Modifier
                    .background(AkortColors.Tray, RoundedCornerShape(8.dp))
                    .padding(horizontal = 8.dp, vertical = 4.dp)
            )
            if (activeReadGrants > 0) {
                Spacer(Modifier.width(6.dp))
                Text(
                    text = stringResource(R.string.chat_read_grants_count, activeReadGrants),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Accent,
                    modifier = Modifier
                        .background(AkortColors.Tray, RoundedCornerShape(8.dp))
                        .padding(horizontal = 8.dp, vertical = 4.dp)
                )
            }
        }

        if (state.confirmedRecoveryBannerCount > 0) {
            RecoveryBanner(
                count = state.confirmedRecoveryBannerCount,
                isResuming = state.isResumingRecovery,
                onResumeAll = onResumeAll,
                onDismiss = onDismissRecovery,
                modifier = Modifier.padding(horizontal = AkortDimens.SideGutter, vertical = 8.dp)
            )
        }

        if (bridgeError != null && bridgeError != dismissedBridgeError) {
            Surface(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(horizontal = AkortDimens.SideGutter, vertical = 4.dp)
                    .testTag("thread.bridge_error"),
                shape = RoundedCornerShape(AkortDimens.CardRadius),
                color = AkortColors.Warn,
                border = BorderStroke(1.dp, AkortColors.Danger.copy(alpha = 0.45f))
            ) {
                Row(
                    modifier = Modifier.padding(start = 12.dp, end = 4.dp, top = 4.dp, bottom = 4.dp),
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    Text(
                        text = stringResource(R.string.chat_bridge_error_prefix, bridgeError),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Ink,
                        modifier = Modifier.weight(1f)
                    )
                    IconButton(
                        onClick = { dismissedBridgeError = bridgeError },
                        modifier = Modifier.testTag("thread.bridge_error.dismiss")
                    ) {
                        Icon(
                            Icons.Outlined.Close,
                            contentDescription = stringResource(R.string.chat_recovery_dismiss_cd),
                            tint = AkortColors.Muted
                        )
                    }
                }
            }
        }

        LazyRow(
            modifier = Modifier
                .fillMaxWidth()
                .padding(vertical = 4.dp)
                .testTag("thread.filters"),
            contentPadding = PaddingValues(horizontal = AkortDimens.SideGutter),
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            items(ThreadFilter.entries) { filter ->
                val selected = activeFilter == filter
                Button(
                    onClick = { activeFilter = filter },
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("thread.filter.${filter.name.lowercase()}"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = if (selected) AkortColors.Raised else AkortColors.Panel,
                        contentColor = if (selected) AkortColors.Ink else AkortColors.Muted
                    ),
                    shape = RoundedCornerShape(12.dp)
                ) {
                    Text(stringResource(filter.labelRes))
                }
            }
        }

        Box(
            modifier = Modifier
                .weight(1f)
                .fillMaxWidth()
        ) {
            LazyColumn(
                state = transcriptState,
                modifier = Modifier
                    .fillMaxSize()
                    .padding(horizontal = AkortDimens.SideGutter)
                    .testTag("thread.transcript"),
                verticalArrangement = Arrangement.spacedBy(10.dp)
            ) {
                if (activeFilter == ThreadFilter.Latest && latestHandoff != null) {
                    item(key = "handoff-latest") {
                        HandoffNoticeCard(handoff = latestHandoff, compact = true)
                    }
                }

                if (activeFilter == ThreadFilter.Designs) {
                    if (missionDesignGates.isEmpty()) {
                        item(key = "designs-empty") {
                            Text(
                                text = stringResource(R.string.chat_empty_designs),
                                style = MaterialTheme.typography.bodyMedium,
                                color = AkortColors.Muted,
                                modifier = Modifier.padding(vertical = 24.dp)
                            )
                        }
                    } else {
                        items(missionDesignGates, key = { "design-${it.nodeId}" }) { gate ->
                            DesignGateCard(
                                gate = gate,
                                isOffline = state.isEnvironmentDisconnected,
                                feedback = state.composerDraft(DraftKeys.reviseFeedback(gate.nodeId)),
                                waiveReason = state.composerDraft(DraftKeys.waiveReason(gate.nodeId)),
                                onDraftChange = onDraftChange,
                                onApproveDesign = onApproveDesign,
                                onReviseDesign = onReviseDesign,
                                onWaiveDesignGate = onWaiveDesignGate,
                                onRefreshDesignGate = onRefreshDesignGate
                            )
                        }
                    }
                } else {
                    if (visibleMessages.isEmpty()) {
                        item(key = "empty-${activeFilter.name}") {
                            val emptyRes = when (activeFilter) {
                                ThreadFilter.Latest -> R.string.chat_empty_transcript
                                ThreadFilter.Handoffs -> R.string.chat_empty_handoffs
                                else -> R.string.chat_empty_filtered
                            }
                            Text(
                                text = stringResource(emptyRes),
                                style = MaterialTheme.typography.bodyMedium,
                                color = AkortColors.Muted,
                                modifier = Modifier.padding(vertical = 24.dp)
                            )
                        }
                    }

                    items(visibleMessages, key = { "msg-${it.id}" }) { msg ->
                        ThreadMessageCard(
                            msg = msg,
                            isOffline = state.isEnvironmentDisconnected,
                            onFetchArtifact = onFetchArtifact,
                            onOpenSubtree = onOpenSubtree
                        )
                    }

                    if (activeFilter == ThreadFilter.Latest) {
                        items(pendingDesignGates, key = { "pending-design-${it.nodeId}" }) { gate ->
                            DesignGateCard(
                                gate = gate,
                                isOffline = state.isEnvironmentDisconnected,
                                feedback = state.composerDraft(DraftKeys.reviseFeedback(gate.nodeId)),
                                waiveReason = state.composerDraft(DraftKeys.waiveReason(gate.nodeId)),
                                onDraftChange = onDraftChange,
                                onApproveDesign = onApproveDesign,
                                onReviseDesign = onReviseDesign,
                                onWaiveDesignGate = onWaiveDesignGate,
                                onRefreshDesignGate = onRefreshDesignGate
                            )
                        }
                    }

                    if (!state.isEnvironmentDisconnected && pendingForThread.isNotEmpty() && onFlushOutbox != null) {
                        item(key = "outbox-flush") {
                            Button(
                                onClick = { onFlushOutbox() },
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("thread.outbox.flush"),
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = AkortColors.Tray,
                                    contentColor = AkortColors.Ink
                                ),
                                shape = RoundedCornerShape(12.dp)
                            ) {
                                Text(stringResource(R.string.chat_outbox_flush))
                            }
                        }
                    }

                    items(pendingForThread, key = { "outbox-${it.clientRequestId}" }) { item ->
                        val editedBody = state.outboxEdit(item)
                        OutboxCard(
                            item = item,
                            editing = editingOutboxId == item.clientRequestId,
                            editingBody = editedBody.text,
                            onEditingBodyChange = { onDraftChange(editedBody.token, it) },
                            onStartEdit = {
                                editingOutboxId = item.clientRequestId
                                if (editedBody.text.isBlank()) onDraftChange(editedBody.token, item.body)
                            },
                            onCancelEdit = {
                                onDiscardDrafts?.invoke(listOf(editedBody.token))
                                editingOutboxId = null
                            },
                            onSaveEdit = {
                                onEditOutboxEntry?.invoke(item.clientRequestId, editedBody.token)
                                editingOutboxId = null
                            },
                            onCancelEntry = { onCancelOutboxEntry?.invoke(item.clientRequestId) },
                            canEdit = onEditOutboxEntry != null && item.refusedCode == null,
                            canCancel = onCancelOutboxEntry != null
                        )
                    }
                }
            }

            if (activeFilter == ThreadFilter.Latest && visibleMessages.isNotEmpty() && !isAtLatest) {
                Button(
                    onClick = {
                        scope.launch {
                            transcriptState.animateScrollToItem((latestItemCount - 1).coerceAtLeast(0))
                        }
                    },
                    modifier = Modifier
                        .align(Alignment.BottomCenter)
                        .padding(bottom = 8.dp)
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("thread.jump_latest"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Raised,
                        contentColor = AkortColors.Ink
                    ),
                    shape = RoundedCornerShape(12.dp)
                ) {
                    Text(stringResource(R.string.thread_jump_to_latest))
                }
            }
        }

        LazyRow(
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(min = AkortDimens.ActionBandHeight)
                .padding(vertical = 6.dp)
                .testTag("thread.action_band"),
            contentPadding = PaddingValues(horizontal = AkortDimens.SideGutter),
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            if (state.isEnvironmentDisconnected) {
                item(key = "queue-offline") {
                    Button(
                        onClick = { onQueueMessage(draft.token) },
                        enabled = draft.text.isNotBlank(),
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("thread.composer.queue"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary),
                        shape = RoundedCornerShape(12.dp)
                    ) {
                        Text(stringResource(R.string.composer_queue_offline))
                    }
                }
            } else {
                item(key = "send-live") {
                    Button(
                        onClick = { (onSendMessage ?: onQueueMessage)(draft.token) },
                        enabled = draft.text.isNotBlank(),
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("thread.composer.send"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary),
                        shape = RoundedCornerShape(12.dp)
                    ) {
                        Text(stringResource(R.string.composer_send))
                    }
                }
                item(key = "queue-live") {
                    Button(
                        onClick = { onQueueMessage(draft.token) },
                        enabled = draft.text.isNotBlank(),
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("thread.composer.queue"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                        shape = RoundedCornerShape(12.dp)
                    ) {
                        Text(stringResource(R.string.composer_queue))
                    }
                }
                item(key = "steer-live") {
                    Button(
                        onClick = {
                            val agentId = targetAgentId ?: return@Button
                            onSteerAgent?.invoke(agentId, draft.token)
                        },
                        enabled = onSteerAgent != null && targetAgentId != null && draft.text.isNotBlank(),
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("thread.composer.steer"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                        shape = RoundedCornerShape(12.dp)
                    ) {
                        Text(stringResource(R.string.composer_steer))
                    }
                }
                item(key = "stop-live") {
                    Button(
                        onClick = {
                            val agentId = targetAgentId ?: return@Button
                            onStopAgent?.invoke(agentId)
                        },
                        enabled = onStopAgent != null && targetAgentId != null,
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("thread.composer.stop"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Danger),
                        shape = RoundedCornerShape(12.dp)
                    ) {
                        Text(stringResource(R.string.composer_stop))
                    }
                }
                if (mission.isPaused) {
                    item(key = "resume-tree") {
                        Button(
                            onClick = { onResumeMission?.invoke(mission.id) },
                            enabled = onResumeMission != null,
                            modifier = Modifier
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("thread.action.resume_tree"),
                            colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Raised, contentColor = AkortColors.StateRunning),
                            shape = RoundedCornerShape(12.dp)
                        ) {
                            Text(stringResource(R.string.composer_resume_tree))
                        }
                    }
                } else {
                    item(key = "pause-tree") {
                        Button(
                            onClick = { onPauseMission?.invoke(mission.id) },
                            enabled = onPauseMission != null,
                            modifier = Modifier
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("thread.action.pause_tree"),
                            colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.StateStopped),
                            shape = RoundedCornerShape(12.dp)
                        ) {
                            Text(stringResource(R.string.composer_pause_tree))
                        }
                    }
                }
            }
        }

        OutlinedTextField(
            value = draft.text,
            onValueChange = { onDraftChange(draft.token, it) },
            modifier = Modifier
                .fillMaxWidth()
                .heightIn(min = AkortDimens.ComposerFieldHeight)
                .padding(horizontal = AkortDimens.SideGutter, vertical = 8.dp)
                .testTag("thread.composer.input"),
            shape = RoundedCornerShape(AkortDimens.ComposerRadius),
            placeholder = { Text(stringResource(R.string.composer_placeholder), color = AkortColors.Muted) },
            colors = OutlinedTextFieldDefaults.colors(
                focusedContainerColor = AkortColors.Composer,
                unfocusedContainerColor = AkortColors.Composer,
                focusedBorderColor = AkortColors.Focus,
                unfocusedBorderColor = AkortColors.InputEdge,
                focusedTextColor = AkortColors.Ink,
                unfocusedTextColor = AkortColors.Ink
            )
        )
    }
}

@Composable
private fun ThreadMessageCard(
    msg: ThreadMessage,
    isOffline: Boolean,
    onFetchArtifact: (suspend (artifactId: String, expectedSha256: String, maxBytes: Long) -> Result<ArtifactBytesResult>)?,
    onOpenSubtree: ((nodeId: String) -> Unit)?
) {
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("thread.msg.${msg.id}"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, AkortColors.CardEdge)
    ) {
        Column(
            modifier = Modifier.padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(6.dp)
        ) {
            Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                Text("${msg.author} · ${msg.roleBadge}", style = MaterialTheme.typography.titleMedium, color = AkortColors.Ink)
                Text(msg.timestamp, style = MaterialTheme.typography.labelMedium, color = AkortColors.Tertiary)
            }
            TranscriptRichBody(body = msg.body)
            InertAttachmentList(
                attachments = msg.attachments,
                isOffline = isOffline,
                onFetchArtifact = onFetchArtifact
            )
            msg.handoff?.let { handoff ->
                HandoffNoticeCard(handoff = handoff)
            }
            if (msg.spawnLabel != null) {
                Surface(
                    modifier = Modifier
                        .clickable(enabled = msg.spawnSubtreeNodeId != null && onOpenSubtree != null) {
                            msg.spawnSubtreeNodeId?.let { onOpenSubtree?.invoke(it) }
                        }
                        .testTag("thread.spawn.${msg.id}"),
                    shape = RoundedCornerShape(8.dp),
                    color = AkortColors.Raised
                ) {
                    Text(
                        text = msg.spawnLabel,
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Accent,
                        modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp)
                    )
                }
            }
        }
    }
}

@Composable
private fun DesignGateCard(
    gate: DesignGateRecord,
    isOffline: Boolean,
    feedback: ComposerDraft,
    waiveReason: ComposerDraft,
    onDraftChange: (DraftToken, String) -> Unit,
    onApproveDesign: ((nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, contentDigest: String) -> Unit)?,
    onReviseDesign: ((nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, feedback: DraftToken) -> Unit)?,
    onWaiveDesignGate: ((nodeId: String, reviewedStructuralRevision: Long, reason: DraftToken) -> Unit)?,
    onRefreshDesignGate: ((nodeId: String) -> Unit)?
) {
    DesignPreviewCard(
        gate = gate,
        isOffline = isOffline,
        feedback = feedback,
        waiveReason = waiveReason,
        onDraftChange = onDraftChange,
        onApprove = onApproveDesign,
        onRevise = onReviseDesign,
        onWaive = onWaiveDesignGate,
        onRefresh = onRefreshDesignGate
    )
}

@Composable
private fun OutboxCard(
    item: PendingOutboxItem,
    editing: Boolean,
    editingBody: String,
    onEditingBodyChange: (String) -> Unit,
    onStartEdit: () -> Unit,
    onCancelEdit: () -> Unit,
    onSaveEdit: () -> Unit,
    onCancelEntry: () -> Unit,
    canEdit: Boolean,
    canCancel: Boolean
) {
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("thread.outbox.${item.clientRequestId}"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Tray,
        border = BorderStroke(1.dp, AkortColors.Line)
    ) {
        Column(
            modifier = Modifier.padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            if (item.refusedCode != null) {
                RefusedOutboxNotice(item.refusedCode)
            } else {
                Text(
                    text = stringResource(R.string.chat_outbox_pending),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.StateQueued
                )
            }
            item.sendError?.let { OutboxSendErrorNotice(it) }
            if (editing) {
                OutlinedTextField(
                    value = editingBody,
                    onValueChange = onEditingBodyChange,
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("thread.outbox.input.${item.clientRequestId}"),
                    shape = RoundedCornerShape(AkortDimens.ComposerRadius),
                    colors = OutlinedTextFieldDefaults.colors(
                        focusedContainerColor = AkortColors.Composer,
                        unfocusedContainerColor = AkortColors.Composer,
                        focusedBorderColor = AkortColors.Focus,
                        unfocusedBorderColor = AkortColors.InputEdge,
                        focusedTextColor = AkortColors.Ink,
                        unfocusedTextColor = AkortColors.Ink
                    )
                )
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    Button(
                        onClick = onSaveEdit,
                        enabled = editingBody.isNotBlank(),
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("thread.outbox.save.${item.clientRequestId}"),
                        colors = ButtonDefaults.buttonColors(
                            containerColor = AkortColors.Raised,
                            contentColor = AkortColors.Ink
                        ),
                        shape = RoundedCornerShape(12.dp)
                    ) {
                        Text(stringResource(R.string.common_save))
                    }
                    TextButton(
                        onClick = onCancelEdit,
                        modifier = Modifier.heightIn(min = AkortDimens.MinTarget)
                    ) {
                        Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                    }
                }
            } else {
                SelectionContainer {
                    Text(
                        text = item.body,
                        style = MaterialTheme.typography.bodyMedium,
                        color = AkortColors.Body
                    )
                }
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    Text(
                        text = item.createdAtLabel,
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.StateQueued,
                        modifier = Modifier.weight(1f)
                    )
                    TextButton(
                        onClick = onStartEdit,
                        enabled = canEdit,
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("thread.outbox.edit.${item.clientRequestId}")
                    ) {
                        Text(stringResource(R.string.chat_outbox_edit), color = AkortColors.Accent)
                    }
                    TextButton(
                        onClick = onCancelEntry,
                        enabled = canCancel,
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("thread.outbox.cancel.${item.clientRequestId}")
                    ) {
                        Text(stringResource(R.string.chat_outbox_cancel), color = AkortColors.Danger)
                    }
                }
            }
        }
    }
}

@Composable
fun RecoveryBanner(
    count: Int,
    isResuming: Boolean,
    onResumeAll: () -> Unit,
    onDismiss: () -> Unit,
    modifier: Modifier = Modifier
) {
    Surface(
        modifier = modifier
            .fillMaxWidth()
            .testTag("recovery.banner"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Warn,
        border = BorderStroke(1.dp, AkortColors.Reconnect.copy(alpha = 0.45f))
    ) {
        Row(
            modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            Icon(Icons.Outlined.Refresh, contentDescription = null, tint = AkortColors.Reconnect)
            Text(
                text = stringResource(R.string.chat_recovery_restored_count, count),
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Ink,
                modifier = Modifier.weight(1f)
            )
            Button(
                onClick = onResumeAll,
                enabled = !isResuming,
                modifier = Modifier
                    .heightIn(min = AkortDimens.MinTarget)
                    .testTag("recovery.resume_all.button"),
                colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Raised, contentColor = AkortColors.Reconnect),
                shape = RoundedCornerShape(10.dp)
            ) {
                Text(stringResource(R.string.recovery_resume_all))
            }
            IconButton(onClick = onDismiss) {
                Icon(
                    Icons.Outlined.Close,
                    contentDescription = stringResource(R.string.chat_recovery_dismiss_cd),
                    tint = AkortColors.Muted
                )
            }
        }
    }
}
