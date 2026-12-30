package dev.akort.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.AkortUiState
import dev.akort.bridge.ContextPolicy
import dev.akort.bridge.DesignGateState
import dev.akort.bridge.DraftKeys
import dev.akort.bridge.DraftToken
import dev.akort.bridge.LaneInspectionRecord
import dev.akort.bridge.TreeNodeRow
import dev.akort.theme.AgentStateBadge
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens
import dev.akort.ui.chat.DesignPreviewCard
import dev.akort.ui.chat.HandoffNoticeCard
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch

@Composable
fun TreeOutlineScreen(
    state: AkortUiState,
    onOpenThread: () -> Unit,
    onDraftChange: (DraftToken, String) -> Unit,
    onOpenNodeThread: ((TreeNodeRow) -> Unit)? = null,
    onInspectLane: (suspend (nodeId: String) -> LaneInspectionRecord?)? = null,
    onAdoptAgent: ((nodeId: String, agentId: String) -> Unit)? = null,
    onRestartAgent: ((agentId: String, contextPolicy: ContextPolicy) -> Unit)? = null,
    onFailbackAgent: ((agentId: String, pinGeneration: Long) -> Unit)? = null,
    onApproveDesign: ((nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, contentDigest: String) -> Unit)? = null,
    onReviseDesign: ((nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, feedback: DraftToken) -> Unit)? = null,
    onWaiveDesignGate: ((nodeId: String, reviewedStructuralRevision: Long, reason: DraftToken) -> Unit)? = null,
    onOpenMissionTree: ((missionId: String) -> Unit)? = null,
    onStopAgent: ((agentId: String) -> Unit)? = null,
    onSteerAgent: ((agentId: String) -> Unit)? = null,
    focusedNodeId: String? = null,
    onConsumeFocusedNode: (() -> Unit)? = null
) {
    var selectedNodeId by rememberSaveable { mutableStateOf<String?>(null) }
    var breadcrumbAnchorId by rememberSaveable { mutableStateOf<String?>(null) }
    var handledFocusNodeId by rememberSaveable { mutableStateOf<String?>(null) }

    LaunchedEffect(focusedNodeId, state.treeNodes) {
        if (focusedNodeId == null) {
            handledFocusNodeId = null
            return@LaunchedEffect
        }
        if (handledFocusNodeId == focusedNodeId) return@LaunchedEffect
        val node = state.treeNodes.firstOrNull { it.id == focusedNodeId } ?: return@LaunchedEffect
        selectedNodeId = node.id
        if (node.depth >= AkortDimens.TreeMaxVisibleDepth) {
            breadcrumbAnchorId = node.parentId ?: node.id
        }
        handledFocusNodeId = focusedNodeId
        onConsumeFocusedNode?.invoke()
    }

    val selectedNode = state.treeNodes.firstOrNull { it.id == selectedNodeId }
    val currentMissionId = state.treeNodes.firstOrNull()?.missionId
    val baseDepth = state.treeNodes.firstOrNull { it.id == breadcrumbAnchorId }?.depth ?: 0
    val breadcrumbs = if (breadcrumbAnchorId == null) {
        emptyList()
    } else {
        state.treeNodes.filter { it.id == breadcrumbAnchorId || it.depth < baseDepth }
    }

    Box(modifier = Modifier.fillMaxSize().background(AkortColors.Bg)) {
        Column(modifier = Modifier.fillMaxSize()) {
            Text(
                text = stringResource(R.string.tab_tree),
                style = MaterialTheme.typography.titleLarge,
                color = AkortColors.Ink,
                modifier = Modifier.padding(horizontal = AkortDimens.SideGutter, vertical = 16.dp)
            )

            if (state.missions.size > 1) {
                Text(
                    text = stringResource(R.string.tree_mission_picker_label),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted,
                    modifier = Modifier.padding(horizontal = AkortDimens.SideGutter)
                )
                LazyRow(
                    modifier = Modifier
                        .fillMaxWidth()
                        .padding(vertical = 6.dp)
                        .testTag("tree.mission_picker"),
                    contentPadding = PaddingValues(horizontal = AkortDimens.SideGutter),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    items(state.missions, key = { it.id }) { mission ->
                        val selected = mission.id == currentMissionId
                        Button(
                            onClick = {
                                handledFocusNodeId = focusedNodeId
                                onConsumeFocusedNode?.invoke()
                                selectedNodeId = null
                                breadcrumbAnchorId = null
                                onOpenMissionTree?.invoke(mission.id)
                            },
                            enabled = onOpenMissionTree != null,
                            modifier = Modifier
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("tree.mission.${mission.id}"),
                            colors = ButtonDefaults.buttonColors(
                                containerColor = if (selected) AkortColors.Raised else AkortColors.Panel,
                                contentColor = if (selected) AkortColors.Ink else AkortColors.Muted
                            ),
                            shape = RoundedCornerShape(12.dp)
                        ) {
                            Text(mission.project)
                        }
                    }
                }
            }

            if (breadcrumbs.isNotEmpty()) {
                LazyRow(
                    modifier = Modifier
                        .fillMaxWidth()
                        .background(AkortColors.Nav)
                        .padding(horizontal = AkortDimens.SideGutter)
                        .testTag("tree.breadcrumb"),
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    item {
                        TextButton(onClick = { breadcrumbAnchorId = null }) {
                            Text(stringResource(R.string.tree_root), color = AkortColors.Accent)
                        }
                    }
                    items(breadcrumbs, key = { it.id }) { crumb ->
                        Text("/", color = AkortColors.Tertiary)
                        TextButton(onClick = { breadcrumbAnchorId = crumb.id }) {
                            Text(crumb.title, color = AkortColors.Ink)
                        }
                    }
                }
            }

            if (state.treeNodes.isEmpty()) {
                Text(
                    text = stringResource(R.string.tree_empty_nodes),
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Muted,
                    modifier = Modifier.padding(horizontal = AkortDimens.SideGutter, vertical = 24.dp)
                )
            } else {
                LazyColumn(
                    modifier = Modifier
                        .weight(1f)
                        .fillMaxWidth()
                        .padding(horizontal = AkortDimens.SideGutter)
                        .testTag("tree.list"),
                    verticalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    items(state.treeNodes, key = { it.id }) { node ->
                        val relativeDepth = (node.depth - baseDepth).coerceAtLeast(0)
                        val clampedDepth = relativeDepth.coerceAtMost(AkortDimens.TreeMaxVisibleDepth)
                        val isSelected = selectedNodeId == node.id
                        val latestHandoff = state.messagesByThread[node.threadId]
                            ?.lastOrNull { it.handoff != null }
                            ?.handoff
                        val routeLabel = latestHandoff?.toRoute?.modelKey ?: state.fallbackPolicy?.primaryModelKey
                        val planNodeId = resolvePlanNodeId(node, state)
                        val designGate = planNodeId?.let { id -> state.designGates.firstOrNull { it.nodeId == id } }
                        val adoption = state.planAdoptions.firstOrNull { it.agentId == node.id || it.nodeId == node.id }
                        val hasHandoff = state.messagesByThread[node.threadId]?.any { it.handoff != null } == true

                        Surface(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = AkortDimens.TreeRowHeight)
                                .clickable {
                                    handledFocusNodeId = focusedNodeId
                                    onConsumeFocusedNode?.invoke()
                                    selectedNodeId = node.id
                                    if (relativeDepth >= AkortDimens.TreeMaxVisibleDepth) {
                                        breadcrumbAnchorId = node.parentId ?: node.id
                                    }
                                }
                                .testTag("tree.row.${node.id}"),
                            shape = RoundedCornerShape(AkortDimens.CardRadius),
                            color = if (isSelected) AkortColors.Raised else AkortColors.Panel,
                            border = BorderStroke(
                                if (isSelected) 2.dp else 1.dp,
                                if (isSelected) AkortColors.Focus else AkortColors.CardEdge
                            )
                        ) {
                            Row(
                                modifier = Modifier
                                    .padding(
                                        start = (AkortDimens.TreeIndentPerLevel * clampedDepth) + 12.dp,
                                        end = 12.dp,
                                        top = 10.dp,
                                        bottom = 10.dp
                                    ),
                                verticalAlignment = Alignment.CenterVertically
                            ) {
                                Column(
                                    modifier = Modifier.weight(1f),
                                    verticalArrangement = Arrangement.spacedBy(6.dp)
                                ) {
                                    Text(
                                        text = "${node.title} · ${node.roleLabel}",
                                        style = MaterialTheme.typography.titleMedium,
                                        color = AkortColors.Ink,
                                        maxLines = 2,
                                        overflow = TextOverflow.Ellipsis
                                    )
                                    Row(
                                        verticalAlignment = Alignment.CenterVertically,
                                        horizontalArrangement = Arrangement.spacedBy(8.dp)
                                    ) {
                                        AgentStateBadge(state = node.state, overlay = node.overlay)
                                        if (node.hasBlockingDescendant) {
                                            TreeMetaChip(
                                                text = stringResource(R.string.tree_blocking_descendant),
                                                color = AkortColors.StateNeedsYou
                                            )
                                        }
                                    }
                                    if (routeLabel != null || designGate != null) {
                                        Row(
                                            verticalAlignment = Alignment.CenterVertically,
                                            horizontalArrangement = Arrangement.spacedBy(6.dp)
                                        ) {
                                            if (routeLabel != null) {
                                                TreeMetaChip(
                                                    text = stringResource(R.string.tree_route_label, routeLabel),
                                                    color = AkortColors.Muted,
                                                    modifier = Modifier.testTag("tree.route.${node.id}")
                                                )
                                            }
                                            if (designGate != null) {
                                                TreeMetaChip(
                                                    text = stringResource(
                                                        R.string.tree_design_gate_label,
                                                        designGateStateLabel(designGate.state)
                                                    ),
                                                    color = designGateStateColor(designGate.state),
                                                    modifier = Modifier.testTag("tree.design.${node.id}")
                                                )
                                            }
                                        }
                                    }
                                    if (adoption != null || hasHandoff) {
                                        Row(
                                            verticalAlignment = Alignment.CenterVertically,
                                            horizontalArrangement = Arrangement.spacedBy(6.dp)
                                        ) {
                                            if (adoption != null) {
                                                TreeMetaChip(
                                                    text = stringResource(R.string.tree_lane_adopted, adoption.adoptedAtSha),
                                                    color = AkortColors.Accent,
                                                    modifier = Modifier.testTag("tree.adopted.${node.id}")
                                                )
                                            }
                                            if (hasHandoff) {
                                                TreeMetaChip(
                                                    text = stringResource(R.string.handoff_title),
                                                    color = AkortColors.Reconnect,
                                                    modifier = Modifier.testTag("tree.handoff.${node.id}")
                                                )
                                            }
                                        }
                                    }
                                }
                                if (node.foldedCount > 0) {
                                    Text(
                                        text = stringResource(R.string.tree_folded_count, node.foldedCount),
                                        style = MaterialTheme.typography.labelMedium,
                                        color = AkortColors.Accent,
                                        modifier = Modifier
                                            .background(AkortColors.Tray, RoundedCornerShape(8.dp))
                                            .padding(horizontal = 8.dp, vertical = 4.dp)
                                            .testTag("tree.folded.${node.id}")
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }

        if (selectedNode != null) {
            val selectedHandoff = state.messagesByThread[selectedNode.threadId]
                ?.lastOrNull { it.handoff != null }
                ?.handoff
            val selectedPlanNodeId = resolvePlanNodeId(selectedNode, state)
            val selectedGate = selectedPlanNodeId?.let { id -> state.designGates.firstOrNull { it.nodeId == id } }
            val coroutineScope = rememberCoroutineScope()
            var laneInspection by remember(selectedNode.id, selectedPlanNodeId) {
                mutableStateOf<LaneInspectionRecord?>(null)
            }

            LaunchedEffect(selectedNode.id, selectedPlanNodeId, onInspectLane) {
                laneInspection = null
                if (onInspectLane != null && selectedPlanNodeId != null) {
                    laneInspection = try {
                        onInspectLane.invoke(selectedPlanNodeId)
                    } catch (cancelled: CancellationException) {
                        throw cancelled
                    } catch (_: Throwable) {
                        null
                    }
                }
            }

            Surface(
                modifier = Modifier
                    .align(Alignment.BottomCenter)
                    .fillMaxWidth()
                    .padding(8.dp)
                    .heightIn(min = AkortDimens.TreeSheetHeight, max = 600.dp)
                    .testTag("tree.agent.sheet"),
                shape = RoundedCornerShape(AkortDimens.SheetRadius),
                color = AkortColors.Palette,
                border = BorderStroke(1.dp, AkortColors.Line)
            ) {
                Column(
                    modifier = Modifier
                        .verticalScroll(rememberScrollState())
                        .padding(horizontal = AkortDimens.SideGutter, vertical = 16.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp)
                ) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = "${selectedNode.title} · ${selectedNode.roleLabel}",
                                style = MaterialTheme.typography.titleMedium,
                                color = AkortColors.Ink
                            )
                            AgentStateBadge(state = selectedNode.state, overlay = selectedNode.overlay)
                        }
                        IconButton(
                            onClick = {
                                handledFocusNodeId = focusedNodeId
                                onConsumeFocusedNode?.invoke()
                                selectedNodeId = null
                            },
                            modifier = Modifier.testTag("tree.sheet.close")
                        ) {
                            Icon(
                                Icons.Outlined.Close,
                                contentDescription = stringResource(R.string.tree_close_sheet_cd),
                                tint = AkortColors.Muted
                            )
                        }
                    }

                    if (selectedHandoff != null) {
                        HandoffNoticeCard(handoff = selectedHandoff, compact = true)
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp)
                        ) {
                            OutlinedButton(
                                onClick = { onRestartAgent?.invoke(selectedNode.id, ContextPolicy.Compact) },
                                enabled = !state.isEnvironmentDisconnected && onRestartAgent != null,
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("tree.agent.restart"),
                                shape = RoundedCornerShape(12.dp)
                            ) {
                                Text(stringResource(R.string.tree_agent_restart), color = AkortColors.Ink)
                            }
                            OutlinedButton(
                                onClick = { onFailbackAgent?.invoke(selectedNode.id, selectedHandoff.pinGeneration) },
                                enabled = !state.isEnvironmentDisconnected && onFailbackAgent != null,
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("tree.agent.failback"),
                                shape = RoundedCornerShape(12.dp)
                            ) {
                                Text(stringResource(R.string.tree_agent_failback), color = AkortColors.Ink)
                            }
                        }
                    }

                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .testTag("tree.lane.inspection"),
                        verticalArrangement = Arrangement.spacedBy(6.dp)
                    ) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.SpaceBetween
                        ) {
                            Text(
                                text = stringResource(R.string.tree_lane_inspect_title),
                                style = MaterialTheme.typography.titleMedium,
                                color = AkortColors.Ink
                            )
                            TextButton(
                                onClick = {
                                    val inspect = onInspectLane ?: return@TextButton
                                    val targetPlanNodeId = selectedPlanNodeId ?: return@TextButton
                                    coroutineScope.launch {
                                        laneInspection = try {
                                            inspect(targetPlanNodeId)
                                        } catch (cancelled: CancellationException) {
                                            throw cancelled
                                        } catch (_: Throwable) {
                                            null
                                        }
                                    }
                                },
                                enabled = onInspectLane != null && selectedPlanNodeId != null,
                                modifier = Modifier
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("tree.lane.inspect")
                            ) {
                                Text(stringResource(R.string.tree_lane_inspect_action), color = AkortColors.Accent)
                            }
                        }
                        val inspection = laneInspection
                        if (inspection != null) {
                            Text(
                                text = stringResource(R.string.tree_lane_rounds, inspection.reviewRounds),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Body
                            )
                            Text(
                                text = stringResource(R.string.tree_lane_blocking, inspection.blockingOpenCount),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Body
                            )
                            Text(
                                text = stringResource(R.string.tree_lane_untriaged, inspection.untriagedCount),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Body
                            )
                            inspection.verdict?.let { verdict ->
                                Text(
                                    text = stringResource(R.string.tree_lane_verdict, verdict),
                                    style = MaterialTheme.typography.labelMedium,
                                    color = AkortColors.Ink
                                )
                            }
                            inspection.reviewedSha?.let { sha ->
                                Text(
                                    text = sha,
                                    style = MaterialTheme.typography.labelSmall,
                                    fontFamily = FontFamily.Monospace,
                                    color = AkortColors.Tertiary
                                )
                            }
                            val adoption = inspection.adoption
                                ?: state.planAdoptions.firstOrNull {
                                    it.nodeId == inspection.nodeId && it.agentId == selectedNode.id
                                }
                            if (adoption != null) {
                                Text(
                                    text = stringResource(R.string.tree_lane_adopted, adoption.adoptedAtSha),
                                    style = MaterialTheme.typography.labelMedium,
                                    color = AkortColors.Accent
                                )
                            } else if (inspection.nodeId != selectedNode.id) {
                                OutlinedButton(
                                    onClick = {
                                        val adopt = onAdoptAgent ?: return@OutlinedButton
                                        adopt(inspection.nodeId, selectedNode.id)
                                        val inspect = onInspectLane
                                        if (inspect != null) {
                                            coroutineScope.launch {
                                                laneInspection = try {
                                                    inspect(inspection.nodeId)
                                                } catch (cancelled: CancellationException) {
                                                    throw cancelled
                                                } catch (_: Throwable) {
                                                    laneInspection
                                                }
                                            }
                                        }
                                    },
                                    enabled = !state.isEnvironmentDisconnected && onAdoptAgent != null,
                                    modifier = Modifier
                                        .heightIn(min = AkortDimens.MinTarget)
                                        .testTag("tree.lane.adopt"),
                                    shape = RoundedCornerShape(12.dp)
                                ) {
                                    Text(stringResource(R.string.tree_lane_adopt_action), color = AkortColors.Ink)
                                }
                            }
                        }
                    }

                    if (selectedGate != null) {
                        DesignPreviewCard(
                            gate = selectedGate,
                            isOffline = state.isEnvironmentDisconnected,
                            feedback = state.composerDraft(DraftKeys.reviseFeedback(selectedGate.nodeId)),
                            waiveReason = state.composerDraft(DraftKeys.waiveReason(selectedGate.nodeId)),
                            onDraftChange = onDraftChange,
                            onApprove = onApproveDesign,
                            onRevise = onReviseDesign,
                            onWaive = onWaiveDesignGate
                        )
                    }

                    Row(
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                        modifier = Modifier.fillMaxWidth()
                    ) {
                        Button(
                            onClick = { onStopAgent?.invoke(selectedNode.id) },
                            enabled = !state.isEnvironmentDisconnected && onStopAgent != null,
                            modifier = Modifier.weight(1f).heightIn(min = AkortDimens.MinTarget),
                            colors = ButtonDefaults.buttonColors(
                                containerColor = AkortColors.Tray,
                                contentColor = AkortColors.Danger
                            ),
                            shape = RoundedCornerShape(12.dp)
                        ) {
                            Text(stringResource(R.string.composer_stop))
                        }
                        Button(
                            onClick = { onSteerAgent?.invoke(selectedNode.id) },
                            enabled = !state.isEnvironmentDisconnected && onSteerAgent != null,
                            modifier = Modifier.weight(1f).heightIn(min = AkortDimens.MinTarget),
                            colors = ButtonDefaults.buttonColors(
                                containerColor = AkortColors.Tray,
                                contentColor = AkortColors.Ink
                            ),
                            shape = RoundedCornerShape(12.dp)
                        ) {
                            Text(stringResource(R.string.composer_steer))
                        }
                        Button(
                            onClick = { onOpenNodeThread?.invoke(selectedNode) ?: onOpenThread() },
                            modifier = Modifier
                                .weight(1f)
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("tree.sheet.thread"),
                            colors = ButtonDefaults.buttonColors(
                                containerColor = AkortColors.Primary,
                                contentColor = AkortColors.OnPrimary
                            ),
                            shape = RoundedCornerShape(12.dp)
                        ) {
                            Text(stringResource(R.string.tree_sheet_thread))
                        }
                    }
                }
            }
        }
    }
}

private fun resolvePlanNodeId(node: TreeNodeRow, state: AkortUiState): String? {
    val explicit = node.planNodeId?.takeIf { it.isNotBlank() }
    if (explicit != null) return explicit
    val adopted = state.planAdoptions.firstOrNull { it.agentId == node.id || it.nodeId == node.id }
    if (adopted != null) return adopted.nodeId
    return state.designGates.firstOrNull { it.nodeId == node.id }?.nodeId
}

@Composable
private fun TreeMetaChip(
    text: String,
    color: Color,
    modifier: Modifier = Modifier
) {
    Text(
        text = text,
        style = MaterialTheme.typography.labelMedium,
        color = color,
        maxLines = 1,
        overflow = TextOverflow.Ellipsis,
        modifier = modifier
            .background(AkortColors.Tray, RoundedCornerShape(8.dp))
            .padding(horizontal = 8.dp, vertical = 4.dp)
    )
}

@Composable
private fun designGateStateLabel(state: DesignGateState): String = when (state) {
    DesignGateState.Pending -> stringResource(R.string.design_state_pending)
    DesignGateState.Approved -> stringResource(R.string.design_state_approved)
    DesignGateState.Revise -> stringResource(R.string.design_state_revise)
    DesignGateState.Waived -> stringResource(R.string.design_state_waived)
}

private fun designGateStateColor(state: DesignGateState) = when (state) {
    DesignGateState.Pending -> AkortColors.StateNeedsYou
    DesignGateState.Approved -> AkortColors.StateRunning
    DesignGateState.Revise -> AkortColors.Danger
    DesignGateState.Waived -> AkortColors.StateStopped
}
