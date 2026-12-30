package dev.akort.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.AkortUiState
import dev.akort.bridge.DesignArtifactSource
import dev.akort.bridge.DesignGateRecord
import dev.akort.bridge.DesignGateState
import dev.akort.bridge.DraftKeys
import dev.akort.bridge.DraftToken
import dev.akort.bridge.LaneInspectionRecord
import dev.akort.bridge.MissionRoiSummaryRecord
import dev.akort.bridge.MissionRow
import dev.akort.bridge.NeedsYouKind
import dev.akort.bridge.PendingOutboxItem
import dev.akort.bridge.PlanAdoptionRecord
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens
import dev.akort.ui.inbox.InboxErrorBanner
import dev.akort.ui.inbox.InboxOfflineBanner
import dev.akort.ui.inbox.OutboxSendErrorNotice
import dev.akort.ui.inbox.RefusedOutboxNotice
import dev.akort.ui.inbox.RetiredIntentsDiscardControl
import dev.akort.ui.inbox.designGateStateLabel
import dev.akort.ui.inbox.formatMicrosUsd
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import java.util.Locale

enum class PlanPrFilter(val labelRes: Int) {
    All(R.string.plan_pr_filter_all),
    PlanPr(R.string.plan_pr_filter_plan_pr),
    NewMission(R.string.plan_pr_filter_new_mission),
    Outbox(R.string.plan_pr_filter_outbox)
}

data class PlanPrActions(
    val onApproveDesign: (String, Long, Long, String) -> Unit = { _, _, _, _ -> },
    val onReviseDesign: (String, Long, Long, DraftToken) -> Unit = { _, _, _, _ -> },
    val onWaiveDesignGate: (String, Long, DraftToken) -> Unit = { _, _, _ -> },
    val onRefreshDesignGate: (String) -> Unit = {},
    val onAdoptAgent: (DraftToken, DraftToken) -> Unit = { _, _ -> },
    val onInspectLane: suspend (String) -> LaneInspectionRecord? = { null },
    val onRefreshMissionRoi: (String) -> Unit = {},
    val onDraftChange: (DraftToken, String) -> Unit = { _, _ -> },
    val onDiscardDrafts: (List<DraftToken>) -> Unit = {},
    val onSendNewMission: (threadId: String, title: DraftToken, prompt: DraftToken) -> Boolean = { _, _, _ -> false },
    val onQueueNewMission: (threadId: String, title: DraftToken, prompt: DraftToken) -> Boolean = { _, _, _ -> false },
    val onConnectHost: (String) -> Unit = {},
    val onEditOutboxEntry: (String, DraftToken) -> Unit = { _, _ -> },
    val onCancelOutboxEntry: (String) -> Unit = {},
    val onFlushOutbox: () -> Unit = {},
    val onOpenThreadQueue: (String) -> Unit = {},
    val onFetchRetiredIntents: suspend (String) -> Result<List<PendingOutboxItem>> = { Result.success(emptyList()) },
    val onDiscardRetiredIntents: (String, List<String>) -> Unit = { _, _ -> },
    val onClearDeepLinkPr: () -> Unit = {},
    val onOpenMissionTree: ((MissionRow) -> Unit)? = null,
    val onOpenMissionThread: ((MissionRow) -> Unit)? = null
) {
    companion object {
        fun from(
            viewModel: AkortMobileViewModel,
            onOpenMissionTree: ((MissionRow) -> Unit)? = null,
            onOpenMissionThread: ((MissionRow) -> Unit)? = null
        ): PlanPrActions = PlanPrActions(
            onApproveDesign = viewModel::approveDesign,
            onReviseDesign = viewModel::reviseDesign,
            onWaiveDesignGate = viewModel::waiveDesignGate,
            onRefreshDesignGate = viewModel::refreshDesignGate,
            onAdoptAgent = viewModel::adoptTypedAgent,
            onInspectLane = viewModel::inspectLane,
            onRefreshMissionRoi = viewModel::refreshMissionRoi,
            onDraftChange = viewModel::updateDraft,
            onDiscardDrafts = viewModel::discardDrafts,
            onSendNewMission = viewModel::sendNewMission,
            onQueueNewMission = viewModel::queueNewMission,
            onConnectHost = viewModel::connectHost,
            onEditOutboxEntry = viewModel::editOutboxEntry,
            onCancelOutboxEntry = viewModel::cancelOutboxEntry,
            onFlushOutbox = viewModel::flushOutbox,
            onOpenThreadQueue = viewModel::openThreadQueue,
            onFetchRetiredIntents = viewModel::fetchRetiredIntents,
            onDiscardRetiredIntents = viewModel::discardRetiredIntents,
            onClearDeepLinkPr = viewModel::clearActiveDeepLinkPr,
            onOpenMissionTree = onOpenMissionTree,
            onOpenMissionThread = onOpenMissionThread
        )
    }
}

@Composable
fun PlanPrScreen(
    state: AkortUiState,
    actions: PlanPrActions = PlanPrActions()
) {
    val scope = rememberCoroutineScope()
    var filter by rememberSaveable { mutableStateOf(PlanPrFilter.All) }

    // What a dialog or a selection points at belongs to one host; the typed texts are in the draft store.
    val hostId = state.composerEnvironmentId
    var showAdoptDialog by rememberSaveable(hostId) { mutableStateOf(false) }
    val laneInspections = remember(hostId) { mutableStateMapOf<String, LaneInspectionRecord>() }
    var reviseTarget by remember(hostId) { mutableStateOf<DesignGateRecord?>(null) }
    var waiveTarget by remember(hostId) { mutableStateOf<DesignGateRecord?>(null) }
    var selectedMissionId by rememberSaveable(hostId) { mutableStateOf<String?>(null) }
    var lastSubmittedTarget by rememberSaveable(hostId) { mutableStateOf<String?>(null) }
    var editingOutboxItem by remember(hostId) { mutableStateOf<PendingOutboxItem?>(null) }
    var cancellingOutboxItem by remember(hostId) { mutableStateOf<PendingOutboxItem?>(null) }

    val adoptNode = state.composerDraft(DraftKeys.ADOPT_NODE)
    val adoptAgent = state.composerDraft(DraftKeys.ADOPT_AGENT)
    val manualThread = state.composerDraft(DraftKeys.NEW_MISSION_THREAD)
    val missionTitle = state.composerDraft(DraftKeys.NEW_MISSION_TITLE)
    val missionPrompt = state.composerDraft(DraftKeys.NEW_MISSION_PROMPT)

    val missionsById = remember(state.missions) { state.missions.associateBy { it.id } }
    val prCiChecks = remember(state.needsYouItems) {
        state.needsYouItems.filter { it.kind == NeedsYouKind.FailedCi && it.desktopOutcome == null }
    }
    val retiredHosts = remember(state.pairedHosts) { state.pairedHosts.filter { it.hasRetiredIntents } }
    val selectedMission = state.missions.firstOrNull { it.id == selectedMissionId } ?: state.missions.firstOrNull()
    val resolvedNewMissionThreadId = selectedMission?.rootThreadId ?: manualThread.text.trim()

    val showPlanPr = filter == PlanPrFilter.All || filter == PlanPrFilter.PlanPr
    val showNewMission = filter == PlanPrFilter.All || filter == PlanPrFilter.NewMission
    val showOutbox = filter == PlanPrFilter.All || filter == PlanPrFilter.Outbox

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(AkortColors.Bg)
            .padding(horizontal = AkortDimens.SideGutter)
            .testTag("plan_pr.list"),
        verticalArrangement = Arrangement.spacedBy(12.dp)
    ) {
        item(key = "plan_pr_header") {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .padding(top = 16.dp),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(
                    text = stringResource(R.string.plan_pr_title),
                    style = MaterialTheme.typography.titleLarge,
                    color = AkortColors.Ink
                )
                Text(
                    text = pluralStringResource(R.plurals.missions_count, state.missions.size, state.missions.size),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted,
                    modifier = Modifier.testTag("plan_pr.missions_count")
                )
            }
        }

        state.lastBridgeError?.let { errorMessage ->
            item(key = "plan_pr_error") {
                InboxErrorBanner(message = errorMessage)
            }
        }

        if (state.isEnvironmentDisconnected) {
            item(key = "plan_pr_offline") {
                InboxOfflineBanner()
            }
        }

        state.activeDeepLinkPrId?.let { prId ->
            item(key = "plan_pr_deeplink_$prId") {
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("plan_pr.deeplink_pr"),
                    shape = RoundedCornerShape(AkortDimens.CardRadius),
                    color = AkortColors.Panel,
                    border = BorderStroke(1.dp, AkortColors.Focus)
                ) {
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .padding(14.dp),
                        horizontalArrangement = Arrangement.SpaceBetween,
                        verticalAlignment = Alignment.CenterVertically
                    ) {
                        Text(
                            text = stringResource(R.string.plan_pr_deeplink_pr_title, prId),
                            style = MaterialTheme.typography.titleMedium,
                            color = AkortColors.Ink,
                            modifier = Modifier.weight(1f)
                        )
                        TextButton(
                            onClick = actions.onClearDeepLinkPr,
                            modifier = Modifier
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("plan_pr.deeplink_pr.dismiss")
                        ) {
                            Text(stringResource(R.string.plan_pr_deeplink_pr_dismiss), color = AkortColors.Accent)
                        }
                    }
                }
            }
        }

        item(key = "plan_pr_filters") {
            LazyRow(
                modifier = Modifier.testTag("plan_pr.filters"),
                horizontalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                items(PlanPrFilter.entries, key = { it.name }) { item ->
                    FilterChip(
                        selected = filter == item,
                        onClick = { filter = item },
                        modifier = Modifier
                            .heightIn(min = AkortDimens.FilterChipHeight)
                            .testTag("plan_pr.filter.${item.name}"),
                        label = { Text(stringResource(item.labelRes)) },
                        colors = FilterChipDefaults.filterChipColors(
                            selectedContainerColor = AkortColors.Tint,
                            selectedLabelColor = AkortColors.Ink,
                            containerColor = AkortColors.Panel,
                            labelColor = AkortColors.Muted
                        )
                    )
                }
            }
        }

        if (showPlanPr) {
            item(key = "plan_pr_ci_header") {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("plan_pr.ci.section"),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    Text(
                        text = stringResource(R.string.plan_pr_ci_section_title),
                        style = MaterialTheme.typography.titleMedium,
                        color = AkortColors.Ink
                    )
                    if (prCiChecks.isNotEmpty()) {
                        Text(
                            text = pluralStringResource(R.plurals.needs_you_count, prCiChecks.size, prCiChecks.size),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.StateNeedsYou
                        )
                    }
                }
            }

            if (prCiChecks.isEmpty()) {
                item(key = "plan_pr_ci_empty") {
                    PlanPrEmptyCard(
                        text = stringResource(R.string.plan_pr_ci_empty),
                        tag = "plan_pr.ci.empty"
                    )
                }
            } else {
                items(prCiChecks, key = { "pr_ci_${it.requestId}" }) { item ->
                    Surface(
                        modifier = Modifier
                            .fillMaxWidth()
                            .testTag("plan_pr.ci.${item.requestId}"),
                        shape = RoundedCornerShape(AkortDimens.CardRadius),
                        color = AkortColors.Panel,
                        border = BorderStroke(1.dp, AkortColors.CardEdge)
                    ) {
                        Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text(
                                text = stringResource(R.string.inbox_meta_project_mission, item.project, item.mission),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Accent
                            )
                            Text(item.title, style = MaterialTheme.typography.titleMedium, color = AkortColors.Ink)
                            Text(item.evidenceSummary, style = MaterialTheme.typography.bodyMedium, color = AkortColors.Body)
                        }
                    }
                }
            }

            item(key = "plan_pr_adoptions_header") {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("plan_pr.adoptions.section"),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = stringResource(R.string.plan_pr_adoptions_title),
                            style = MaterialTheme.typography.titleMedium,
                            color = AkortColors.Ink
                        )
                        Text(
                            text = pluralStringResource(
                                R.plurals.plan_adoptions_count,
                                state.planAdoptions.size,
                                state.planAdoptions.size
                            ),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted,
                            modifier = Modifier.testTag("plan_pr.adoptions.count")
                        )
                    }
                    OutlinedButton(
                        onClick = {
                            showAdoptDialog = true
                        },
                        enabled = !state.isEnvironmentDisconnected,
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("plan_pr.adopt.open"),
                        shape = RoundedCornerShape(12.dp)
                    ) {
                        Text(stringResource(R.string.plan_pr_adopt_action), color = AkortColors.Ink)
                    }
                }
            }

            if (state.planAdoptions.isEmpty()) {
                item(key = "plan_pr_adoptions_empty") {
                    PlanPrEmptyCard(
                        text = stringResource(R.string.plan_pr_adoptions_empty),
                        tag = "plan_pr.adoptions.empty"
                    )
                }
            } else {
                items(state.planAdoptions, key = { "adoption_${it.nodeId}_${it.agentId}" }) { adoption ->
                    PlanAdoptionCard(
                        adoption = adoption,
                        inspection = laneInspections[adoption.nodeId],
                        isOffline = state.isEnvironmentDisconnected,
                        onInspectLane = {
                            scope.launch {
                                try {
                                    actions.onInspectLane(adoption.nodeId)?.let { result ->
                                        laneInspections[adoption.nodeId] = result
                                    }
                                } catch (cancelled: CancellationException) {
                                    throw cancelled
                                } catch (_: Throwable) {
                                }
                            }
                        }
                    )
                }
            }

            item(key = "plan_pr_gates_header") {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("plan_pr.gates.section"),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    Text(
                        text = stringResource(R.string.plan_pr_gates_title),
                        style = MaterialTheme.typography.titleMedium,
                        color = AkortColors.Ink
                    )
                    Text(
                        text = pluralStringResource(
                            R.plurals.design_gates_count,
                            state.designGates.size,
                            state.designGates.size
                        ),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted,
                        modifier = Modifier.testTag("plan_pr.gates.count")
                    )
                }
            }

            if (state.designGates.isEmpty()) {
                item(key = "plan_pr_gates_empty") {
                    PlanPrEmptyCard(
                        text = stringResource(R.string.plan_pr_gates_empty),
                        tag = "plan_pr.gates.empty"
                    )
                }
            } else {
                items(state.designGates, key = { "plan_gate_${it.nodeId}" }) { gate ->
                    PlanDesignGateCard(
                        gate = gate,
                        isOffline = state.isEnvironmentDisconnected,
                        onRefresh = { actions.onRefreshDesignGate(gate.nodeId) },
                        onApprove = { structuralRev, artifactRev, digest ->
                            actions.onApproveDesign(gate.nodeId, structuralRev, artifactRev, digest)
                        },
                        onRequestRevise = {
                            reviseTarget = gate
                        },
                        onRequestWaive = {
                            waiveTarget = gate
                        }
                    )
                }
            }

            item(key = "plan_pr_roi_header") {
                Text(
                    text = stringResource(R.string.plan_pr_roi_title),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink,
                    modifier = Modifier.testTag("plan_pr.roi.section")
                )
            }

            if (state.missionRoiSummaries.isEmpty()) {
                item(key = "plan_pr_roi_empty") {
                    PlanPrEmptyCard(
                        text = stringResource(R.string.plan_pr_roi_empty),
                        tag = "plan_pr.roi.empty"
                    )
                }
            } else {
                items(state.missionRoiSummaries.entries.toList(), key = { "plan_roi_${it.key}" }) { (missionId, roi) ->
                    val mission = missionsById[missionId]
                    PlanMissionRoiCard(
                        missionId = missionId,
                        mission = mission,
                        roi = roi,
                        onRefreshRoi = { actions.onRefreshMissionRoi(missionId) },
                        onOpenTree = mission?.let { m -> actions.onOpenMissionTree?.let { open -> { open(m) } } },
                        onOpenThread = mission?.let { m -> actions.onOpenMissionThread?.let { open -> { open(m) } } }
                    )
                }
            }
        }

        if (showNewMission) {
            item(key = "plan_pr_new_mission") {
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("plan_pr.new_mission.panel"),
                    shape = RoundedCornerShape(AkortDimens.CardRadius),
                    color = AkortColors.Panel,
                    border = BorderStroke(1.dp, AkortColors.CardEdge)
                ) {
                    Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                        Text(
                            text = stringResource(R.string.plan_pr_new_mission_title),
                            style = MaterialTheme.typography.titleMedium,
                            color = AkortColors.Ink
                        )
                        Text(
                            text = stringResource(R.string.plan_pr_new_mission_subtitle),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )

                        Text(
                            text = stringResource(R.string.plan_pr_new_mission_host_label),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                        if (state.machines.isEmpty()) {
                            Text(
                                text = stringResource(R.string.plan_pr_new_mission_host_empty),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Tertiary,
                                modifier = Modifier.testTag("plan_pr.new_mission.hosts_empty")
                            )
                        } else {
                            LazyRow(
                                modifier = Modifier.testTag("plan_pr.new_mission.hosts"),
                                horizontalArrangement = Arrangement.spacedBy(8.dp)
                            ) {
                                items(state.machines, key = { "nm_host_${it.id}" }) { machine ->
                                    FilterChip(
                                        selected = machine.isCurrent,
                                        onClick = { actions.onConnectHost(machine.id) },
                                        modifier = Modifier
                                            .heightIn(min = AkortDimens.FilterChipHeight)
                                            .testTag("plan_pr.new_mission.host.${machine.id}"),
                                        label = { Text("${machine.name} · ${machine.transport.label}") },
                                        colors = FilterChipDefaults.filterChipColors(
                                            selectedContainerColor = AkortColors.Tint,
                                            selectedLabelColor = AkortColors.Ink,
                                            containerColor = AkortColors.Raised,
                                            labelColor = AkortColors.Muted
                                        )
                                    )
                                }
                            }
                        }

                        Text(
                            text = stringResource(R.string.plan_pr_new_mission_target_label),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                        if (state.missions.isEmpty()) {
                            Text(
                                text = stringResource(R.string.plan_pr_new_mission_target_empty),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Tertiary,
                                modifier = Modifier.testTag("plan_pr.new_mission.missions_empty")
                            )
                            OutlinedTextField(
                                value = manualThread.text,
                                onValueChange = { actions.onDraftChange(manualThread.token, it) },
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .testTag("plan_pr.new_mission.thread_input"),
                                singleLine = true,
                                label = { Text(stringResource(R.string.plan_pr_new_mission_thread_id_label)) },
                                shape = RoundedCornerShape(12.dp),
                                colors = planPrTextFieldColors()
                            )
                        } else {
                            LazyRow(
                                modifier = Modifier.testTag("plan_pr.new_mission.targets"),
                                horizontalArrangement = Arrangement.spacedBy(8.dp)
                            ) {
                                items(state.missions, key = { "nm_mission_${it.id}" }) { mission ->
                                    FilterChip(
                                        selected = selectedMission?.id == mission.id,
                                        onClick = { selectedMissionId = mission.id },
                                        modifier = Modifier
                                            .heightIn(min = AkortDimens.FilterChipHeight)
                                            .testTag("plan_pr.new_mission.target.${mission.id}"),
                                        label = { Text("${mission.project} · ${mission.title}") },
                                        colors = FilterChipDefaults.filterChipColors(
                                            selectedContainerColor = AkortColors.Tint,
                                            selectedLabelColor = AkortColors.Ink,
                                            containerColor = AkortColors.Raised,
                                            labelColor = AkortColors.Muted
                                        )
                                    )
                                }
                            }
                        }

                        OutlinedTextField(
                            value = missionTitle.text,
                            onValueChange = { actions.onDraftChange(missionTitle.token, it) },
                            modifier = Modifier
                                .fillMaxWidth()
                                .testTag("plan_pr.new_mission.title_input"),
                            singleLine = true,
                            label = { Text(stringResource(R.string.plan_pr_new_mission_title_label)) },
                            shape = RoundedCornerShape(12.dp),
                            colors = planPrTextFieldColors()
                        )

                        OutlinedTextField(
                            value = missionPrompt.text,
                            onValueChange = { actions.onDraftChange(missionPrompt.token, it) },
                            modifier = Modifier
                                .fillMaxWidth()
                                .testTag("plan_pr.new_mission.prompt_input"),
                            minLines = 2,
                            label = { Text(stringResource(R.string.plan_pr_new_mission_prompt_label)) },
                            shape = RoundedCornerShape(12.dp),
                            colors = planPrTextFieldColors()
                        )

                        val canSubmit = resolvedNewMissionThreadId.isNotEmpty() && missionPrompt.text.isNotBlank()

                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp)
                        ) {
                            Button(
                                onClick = {
                                    if (actions.onSendNewMission(resolvedNewMissionThreadId, missionTitle.token, missionPrompt.token)) {
                                        lastSubmittedTarget = resolvedNewMissionThreadId
                                    }
                                },
                                enabled = canSubmit && !state.isEnvironmentDisconnected,
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("plan_pr.new_mission.send"),
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = AkortColors.Primary,
                                    contentColor = AkortColors.OnPrimary,
                                    disabledContainerColor = AkortColors.Raised,
                                    disabledContentColor = AkortColors.Disabled
                                ),
                                shape = RoundedCornerShape(12.dp)
                            ) {
                                Text(stringResource(R.string.plan_pr_new_mission_send))
                            }

                            OutlinedButton(
                                onClick = {
                                    if (actions.onQueueNewMission(resolvedNewMissionThreadId, missionTitle.token, missionPrompt.token)) {
                                        lastSubmittedTarget = resolvedNewMissionThreadId
                                    }
                                },
                                enabled = canSubmit,
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("plan_pr.new_mission.queue"),
                                shape = RoundedCornerShape(12.dp)
                            ) {
                                Text(
                                    text = stringResource(
                                        if (state.isEnvironmentDisconnected) R.string.plan_pr_new_mission_queue_offline
                                        else R.string.plan_pr_new_mission_queue
                                    ),
                                    color = if (canSubmit) AkortColors.Ink else AkortColors.Disabled
                                )
                            }
                        }

                        lastSubmittedTarget?.let { target ->
                            Text(
                                text = stringResource(R.string.plan_pr_new_mission_dispatched, target),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.StateRunning,
                                modifier = Modifier.testTag("plan_pr.new_mission.status")
                            )
                        }
                    }
                }
            }
        }

        if (showOutbox) {
            item(key = "plan_pr_outbox_panel") {
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("plan_pr.outbox.panel"),
                    shape = RoundedCornerShape(AkortDimens.CardRadius),
                    color = AkortColors.Panel,
                    border = BorderStroke(1.dp, AkortColors.CardEdge)
                ) {
                    Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(
                                text = stringResource(R.string.plan_pr_outbox_title),
                                style = MaterialTheme.typography.titleMedium,
                                color = AkortColors.Ink
                            )
                            Text(
                                text = pluralStringResource(
                                    R.plurals.queued_messages_count,
                                    state.pendingOutbox.size,
                                    state.pendingOutbox.size
                                ),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Muted,
                                modifier = Modifier.testTag("plan_pr.outbox.count")
                            )
                        }

                        if (state.isEnvironmentDisconnected) {
                            Text(
                                text = stringResource(R.string.plan_pr_outbox_offline_hint),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Reconnect,
                                modifier = Modifier.testTag("plan_pr.outbox.offline_hint")
                            )
                        }

                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.spacedBy(8.dp)
                        ) {
                            Button(
                                onClick = actions.onFlushOutbox,
                                enabled = !state.isEnvironmentDisconnected && state.pendingOutbox.isNotEmpty(),
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("plan_pr.outbox.flush"),
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = AkortColors.Tray,
                                    contentColor = AkortColors.Ink,
                                    disabledContainerColor = AkortColors.Raised,
                                    disabledContentColor = AkortColors.Disabled
                                ),
                                shape = RoundedCornerShape(12.dp)
                            ) {
                                Text(stringResource(R.string.plan_pr_outbox_flush))
                            }

                            val queueThreadId = state.pendingOutbox.firstOrNull()?.threadId
                                ?: selectedMission?.rootThreadId
                            if (queueThreadId != null) {
                                OutlinedButton(
                                    onClick = { actions.onOpenThreadQueue(queueThreadId) },
                                    modifier = Modifier
                                        .heightIn(min = AkortDimens.MinTarget)
                                        .testTag("plan_pr.outbox.refresh"),
                                    shape = RoundedCornerShape(12.dp)
                                ) {
                                    Text(stringResource(R.string.plan_pr_outbox_refresh), color = AkortColors.Ink)
                                }
                            }
                        }

                        if (state.pendingOutbox.isEmpty()) {
                            Text(
                                text = stringResource(R.string.plan_pr_outbox_empty),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Muted,
                                modifier = Modifier.testTag("plan_pr.outbox.empty")
                            )
                        } else {
                            state.pendingOutbox.forEach { item ->
                                Surface(
                                    modifier = Modifier
                                        .fillMaxWidth()
                                        .testTag("plan_pr.outbox.item.${item.clientRequestId}"),
                                    shape = RoundedCornerShape(12.dp),
                                    color = AkortColors.Raised,
                                    border = BorderStroke(1.dp, AkortColors.Hairline)
                                ) {
                                    Column(
                                        modifier = Modifier.padding(10.dp),
                                        verticalArrangement = Arrangement.spacedBy(4.dp)
                                    ) {
                                        SelectionContainer {
                                            Text(
                                                text = item.body,
                                                style = MaterialTheme.typography.bodyMedium,
                                                color = AkortColors.Ink
                                            )
                                        }
                                        item.refusedCode?.let { RefusedOutboxNotice(it) }
                                        item.sendError?.let { OutboxSendErrorNotice(it) }
                                        Text(
                                            text = stringResource(
                                                R.string.inbox_outbox_item_host,
                                                item.environmentId,
                                                item.deviceId
                                            ),
                                            style = MaterialTheme.typography.labelSmall,
                                            color = AkortColors.Tertiary
                                        )
                                        Text(
                                            text = stringResource(R.string.inbox_outbox_item_thread, item.threadId),
                                            style = MaterialTheme.typography.labelSmall,
                                            color = AkortColors.Tertiary
                                        )
                                        Text(
                                            text = item.createdAtLabel,
                                            style = MaterialTheme.typography.labelSmall,
                                            color = AkortColors.Muted
                                        )
                                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                            Button(
                                                onClick = {
                                                    val edit = state.outboxEdit(item)
                                                    if (edit.text.isBlank()) actions.onDraftChange(edit.token, item.body)
                                                    editingOutboxItem = item
                                                },
                                                enabled = item.refusedCode == null,
                                                modifier = Modifier
                                                    .weight(1f)
                                                    .heightIn(min = AkortDimens.MinTarget)
                                                    .testTag("plan_pr.outbox.edit.${item.clientRequestId}"),
                                                colors = ButtonDefaults.buttonColors(
                                                    containerColor = AkortColors.Tray,
                                                    contentColor = AkortColors.Ink
                                                ),
                                                shape = RoundedCornerShape(10.dp)
                                            ) {
                                                Text(stringResource(R.string.inbox_outbox_edit))
                                            }
                                            Button(
                                                onClick = { cancellingOutboxItem = item },
                                                modifier = Modifier
                                                    .weight(1f)
                                                    .heightIn(min = AkortDimens.MinTarget)
                                                    .testTag("plan_pr.outbox.cancel.${item.clientRequestId}"),
                                                colors = ButtonDefaults.buttonColors(
                                                    containerColor = AkortColors.Tray,
                                                    contentColor = AkortColors.Danger
                                                ),
                                                shape = RoundedCornerShape(10.dp)
                                            ) {
                                                Text(stringResource(R.string.inbox_outbox_cancel_entry))
                                            }
                                        }
                                    }
                                }
                            }
                        }

                        retiredHosts.forEach { host ->
                            Surface(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .testTag("plan_pr.outbox.retired.${host.envId}"),
                                shape = RoundedCornerShape(12.dp),
                                color = AkortColors.Warn,
                                border = BorderStroke(1.dp, AkortColors.Reconnect)
                            ) {
                                Column(
                                    modifier = Modifier.padding(10.dp),
                                    verticalArrangement = Arrangement.spacedBy(4.dp)
                                ) {
                                    Text(
                                        text = if (host.retiredIntentsUnreadable) {
                                            stringResource(R.string.inbox_retired_unreadable, host.envId)
                                        } else {
                                            pluralStringResource(
                                                R.plurals.retired_intents_count,
                                                host.retiredIntentCount.toInt(),
                                                host.retiredIntentCount.toInt(),
                                                host.envId
                                            )
                                        },
                                        style = MaterialTheme.typography.labelMedium,
                                        color = AkortColors.Reconnect
                                    )
                                    RetiredIntentsDiscardControl(
                                        envId = host.envId,
                                        buttonTag = "plan_pr.outbox.retired_discard.${host.envId}",
                                        onFetchRetiredIntents = actions.onFetchRetiredIntents,
                                        onDiscardRetiredIntents = actions.onDiscardRetiredIntents
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }

        item(key = "plan_pr_spacer") { Spacer(Modifier.height(16.dp)) }
    }

    if (showAdoptDialog) {
        AlertDialog(
            onDismissRequest = { showAdoptDialog = false },
            containerColor = AkortColors.Palette,
            title = { Text(stringResource(R.string.plan_pr_adopt_dialog_title), color = AkortColors.Ink) },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedTextField(
                        value = adoptNode.text,
                        onValueChange = { actions.onDraftChange(adoptNode.token, it) },
                        modifier = Modifier
                            .fillMaxWidth()
                            .testTag("plan_pr.adopt.node_input"),
                        singleLine = true,
                        label = { Text(stringResource(R.string.plan_pr_adopt_node_label)) },
                        shape = RoundedCornerShape(12.dp),
                        colors = planPrTextFieldColors()
                    )
                    OutlinedTextField(
                        value = adoptAgent.text,
                        onValueChange = { actions.onDraftChange(adoptAgent.token, it) },
                        modifier = Modifier
                            .fillMaxWidth()
                            .testTag("plan_pr.adopt.agent_input"),
                        singleLine = true,
                        label = { Text(stringResource(R.string.plan_pr_adopt_agent_label)) },
                        shape = RoundedCornerShape(12.dp),
                        colors = planPrTextFieldColors()
                    )
                }
            },
            dismissButton = {
                TextButton(onClick = { showAdoptDialog = false }) {
                    Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        actions.onAdoptAgent(adoptNode.token, adoptAgent.token)
                        showAdoptDialog = false
                    },
                    enabled = adoptNode.text.isNotBlank() && adoptAgent.text.isNotBlank(),
                    modifier = Modifier.testTag("plan_pr.adopt.submit"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Primary,
                        contentColor = AkortColors.OnPrimary
                    )
                ) {
                    Text(stringResource(R.string.plan_pr_adopt_submit))
                }
            }
        )
    }

    reviseTarget?.let { gate ->
        val feedback = state.composerDraft(DraftKeys.reviseFeedback(gate.nodeId))
        val structuralRev = gate.nodeStructuralRevision
        val artifact = gate.artifact
        AlertDialog(
            onDismissRequest = { reviseTarget = null },
            containerColor = AkortColors.Palette,
            title = { Text(stringResource(R.string.inbox_gate_revise_dialog_title), color = AkortColors.Ink) },
            text = {
                OutlinedTextField(
                    value = feedback.text,
                    onValueChange = { actions.onDraftChange(feedback.token, it) },
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("plan_pr.gate.revise_input"),
                    label = { Text(stringResource(R.string.inbox_gate_revise_dialog_label)) },
                    shape = RoundedCornerShape(12.dp),
                    colors = planPrTextFieldColors()
                )
            },
            dismissButton = {
                TextButton(onClick = { reviseTarget = null }) {
                    Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        if (structuralRev != null && artifact != null) {
                            actions.onReviseDesign(gate.nodeId, structuralRev, artifact.revision, feedback.token)
                        }
                        reviseTarget = null
                    },
                    enabled = feedback.text.isNotBlank() && structuralRev != null && artifact != null,
                    modifier = Modifier.testTag("plan_pr.gate.revise_confirm"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Primary,
                        contentColor = AkortColors.OnPrimary
                    )
                ) {
                    Text(stringResource(R.string.inbox_gate_revise))
                }
            }
        )
    }

    waiveTarget?.let { gate ->
        val reason = state.composerDraft(DraftKeys.waiveReason(gate.nodeId))
        val structuralRev = gate.nodeStructuralRevision
        AlertDialog(
            onDismissRequest = { waiveTarget = null },
            containerColor = AkortColors.Palette,
            title = { Text(stringResource(R.string.inbox_gate_waive_dialog_title), color = AkortColors.Ink) },
            text = {
                OutlinedTextField(
                    value = reason.text,
                    onValueChange = { actions.onDraftChange(reason.token, it) },
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("plan_pr.gate.waive_input"),
                    label = { Text(stringResource(R.string.inbox_gate_waive_dialog_label)) },
                    shape = RoundedCornerShape(12.dp),
                    colors = planPrTextFieldColors()
                )
            },
            dismissButton = {
                TextButton(onClick = { waiveTarget = null }) {
                    Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        if (structuralRev != null) {
                            actions.onWaiveDesignGate(gate.nodeId, structuralRev, reason.token)
                        }
                        waiveTarget = null
                    },
                    enabled = reason.text.isNotBlank() && structuralRev != null,
                    modifier = Modifier.testTag("plan_pr.gate.waive_confirm"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Danger,
                        contentColor = AkortColors.Bg
                    )
                ) {
                    Text(stringResource(R.string.inbox_gate_waive))
                }
            }
        )
    }

    cancellingOutboxItem?.let { item ->
        AlertDialog(
            onDismissRequest = { cancellingOutboxItem = null },
            containerColor = AkortColors.Palette,
            title = { Text(stringResource(R.string.inbox_outbox_cancel_dialog_title), color = AkortColors.Ink) },
            text = {
                Text(
                    text = stringResource(R.string.inbox_outbox_cancel_dialog_message),
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Body
                )
            },
            dismissButton = {
                TextButton(onClick = { cancellingOutboxItem = null }) {
                    Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        actions.onCancelOutboxEntry(item.clientRequestId)
                        cancellingOutboxItem = null
                    },
                    modifier = Modifier.testTag("plan_pr.outbox.cancel_confirm"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Danger,
                        contentColor = AkortColors.Bg
                    )
                ) {
                    Text(stringResource(R.string.inbox_outbox_cancel_confirm))
                }
            }
        )
    }

    editingOutboxItem?.let { item ->
        val editedBody = state.outboxEdit(item)
        val closeEditor = {
            actions.onDiscardDrafts(listOf(editedBody.token))
            editingOutboxItem = null
        }
        AlertDialog(
            onDismissRequest = closeEditor,
            containerColor = AkortColors.Palette,
            title = { Text(stringResource(R.string.inbox_outbox_edit_dialog_title), color = AkortColors.Ink) },
            text = {
                OutlinedTextField(
                    value = editedBody.text,
                    onValueChange = { actions.onDraftChange(editedBody.token, it) },
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("plan_pr.outbox.edit_input"),
                    shape = RoundedCornerShape(12.dp),
                    colors = planPrTextFieldColors()
                )
            },
            dismissButton = {
                TextButton(onClick = closeEditor) {
                    Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        actions.onEditOutboxEntry(item.clientRequestId, editedBody.token)
                        editingOutboxItem = null
                    },
                    enabled = editedBody.text.isNotBlank(),
                    modifier = Modifier.testTag("plan_pr.outbox.edit_save"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Primary,
                        contentColor = AkortColors.OnPrimary
                    )
                ) {
                    Text(stringResource(R.string.common_save))
                }
            }
        )
    }
}

@Composable
private fun PlanPrEmptyCard(text: String, tag: String) {
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag(tag),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, AkortColors.CardEdge)
    ) {
        Text(
            text = text,
            style = MaterialTheme.typography.bodyMedium,
            color = AkortColors.Muted,
            modifier = Modifier.padding(14.dp)
        )
    }
}

@Composable
private fun PlanAdoptionCard(
    adoption: PlanAdoptionRecord,
    inspection: LaneInspectionRecord?,
    isOffline: Boolean,
    onInspectLane: () -> Unit
) {
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("plan_pr.adoption.${adoption.nodeId}.${adoption.agentId}"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, AkortColors.CardEdge)
    ) {
        Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(
                    text = stringResource(R.string.inbox_adoption_node, adoption.nodeId),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink
                )
                TextButton(
                    onClick = onInspectLane,
                    enabled = !isOffline,
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("plan_pr.adoption.inspect.${adoption.nodeId}")
                ) {
                    Text(stringResource(R.string.plan_pr_inspect_lane), color = AkortColors.Accent)
                }
            }
            Text(
                text = stringResource(R.string.inbox_adoption_agent, adoption.agentId),
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Body
            )
            Text(
                text = stringResource(R.string.inbox_adoption_sha, adoption.adoptedAtSha),
                style = MaterialTheme.typography.labelSmall,
                color = AkortColors.Tertiary
            )
            if (inspection != null) {
                Text(
                    text = stringResource(
                        R.string.plan_pr_lane_summary,
                        inspection.reviewRounds,
                        inspection.blockingOpenCount.toInt(),
                        inspection.untriagedCount.toInt()
                    ),
                    style = MaterialTheme.typography.labelSmall,
                    color = AkortColors.Muted,
                    modifier = Modifier.testTag("plan_pr.adoption.inspection.${adoption.nodeId}")
                )
                inspection.verdict?.let { verdict ->
                    Text(
                        text = stringResource(R.string.plan_pr_lane_verdict, verdict),
                        style = MaterialTheme.typography.labelSmall,
                        color = AkortColors.StateRunning
                    )
                }
            }
        }
    }
}

@Composable
private fun PlanDesignGateCard(
    gate: DesignGateRecord,
    isOffline: Boolean,
    onRefresh: () -> Unit,
    onApprove: (Long, Long, String) -> Unit,
    onRequestRevise: () -> Unit,
    onRequestWaive: () -> Unit
) {
    val structuralRev = gate.nodeStructuralRevision
    val artifact = gate.artifact
    val gateControlsEnabled = !isOffline && structuralRev != null

    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("plan_pr.gate.${gate.nodeId}"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, AkortColors.CardEdge)
    ) {
        Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(
                    text = stringResource(R.string.inbox_gate_node, gate.nodeId),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink
                )
                TextButton(
                    onClick = onRefresh,
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("plan_pr.gate.refresh.${gate.nodeId}")
                ) {
                    Text(stringResource(R.string.inbox_gate_refresh), color = AkortColors.Accent)
                }
            }
            Text(
                text = stringResource(R.string.inbox_gate_state, designGateStateLabel(gate.state)),
                style = MaterialTheme.typography.labelMedium,
                color = when (gate.state) {
                    DesignGateState.Approved -> AkortColors.StateDone
                    DesignGateState.Revise -> AkortColors.Reconnect
                    DesignGateState.Waived -> AkortColors.Accent
                    DesignGateState.Pending -> AkortColors.StateNeedsYou
                }
            )
            when (val source = artifact?.source) {
                is DesignArtifactSource.Path -> Text(
                    text = stringResource(R.string.inbox_gate_artifact_path, source.path),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Body
                )
                is DesignArtifactSource.ExternalRef -> Text(
                    text = stringResource(R.string.inbox_gate_artifact_external, source.externalRef),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Body
                )
                is DesignArtifactSource.Unknown -> Text(
                    text = stringResource(R.string.inbox_gate_artifact_unknown),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Body
                )
                null -> Text(
                    text = stringResource(R.string.inbox_gate_artifact_unknown),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }
            if (artifact != null) {
                Text(
                    text = stringResource(R.string.inbox_gate_artifact_digest, artifact.contentDigest),
                    style = MaterialTheme.typography.labelSmall,
                    color = AkortColors.Tertiary
                )
            }
            gate.decidedBy?.let { decidedBy ->
                Text(
                    text = stringResource(R.string.inbox_gate_decided_by, decidedBy),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }
            gate.reason?.let { reason ->
                Text(
                    text = stringResource(R.string.inbox_gate_reason, reason),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.fillMaxWidth()) {
                if (artifact != null && gate.state != DesignGateState.Approved) {
                    Button(
                        onClick = {
                            if (structuralRev != null) {
                                onApprove(structuralRev, artifact.revision, artifact.contentDigest)
                            }
                        },
                        enabled = gateControlsEnabled,
                        modifier = Modifier
                            .weight(1f)
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("plan_pr.gate.approve.${gate.nodeId}"),
                        colors = ButtonDefaults.buttonColors(
                            containerColor = AkortColors.Tray,
                            contentColor = AkortColors.Ink
                        ),
                        shape = RoundedCornerShape(10.dp)
                    ) {
                        Text(stringResource(R.string.inbox_gate_approve))
                    }
                }
                if (artifact != null) {
                    Button(
                        onClick = onRequestRevise,
                        enabled = gateControlsEnabled,
                        modifier = Modifier
                            .weight(1f)
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("plan_pr.gate.revise.${gate.nodeId}"),
                        colors = ButtonDefaults.buttonColors(
                            containerColor = AkortColors.Tray,
                            contentColor = AkortColors.Ink
                        ),
                        shape = RoundedCornerShape(10.dp)
                    ) {
                        Text(stringResource(R.string.inbox_gate_revise))
                    }
                }
                if (gate.state != DesignGateState.Waived) {
                    Button(
                        onClick = onRequestWaive,
                        enabled = gateControlsEnabled,
                        modifier = Modifier
                            .weight(1f)
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("plan_pr.gate.waive.${gate.nodeId}"),
                        colors = ButtonDefaults.buttonColors(
                            containerColor = AkortColors.Tray,
                            contentColor = AkortColors.Danger
                        ),
                        shape = RoundedCornerShape(10.dp)
                    ) {
                        Text(stringResource(R.string.inbox_gate_waive))
                    }
                }
            }
        }
    }
}

@Composable
private fun PlanMissionRoiCard(
    missionId: String,
    mission: MissionRow?,
    roi: MissionRoiSummaryRecord,
    onRefreshRoi: () -> Unit,
    onOpenTree: (() -> Unit)?,
    onOpenThread: (() -> Unit)?
) {
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("plan_pr.roi.$missionId"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, AkortColors.CardEdge)
    ) {
        Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(
                    text = mission?.let { "${it.project} · ${it.title}" } ?: missionId,
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink,
                    modifier = Modifier.weight(1f)
                )
                TextButton(
                    onClick = onRefreshRoi,
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("plan_pr.roi.refresh.$missionId")
                ) {
                    Text(stringResource(R.string.settings_roi_refresh), color = AkortColors.Accent)
                }
            }
            Text(
                text = stringResource(
                    R.string.settings_roi_mission_cost,
                    formatMicrosUsd(roi.observedCostMicros),
                    formatMicrosUsd(roi.coordinatorCostMicros),
                    formatMicrosUsd(roi.routingSavingsMicros)
                ),
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Body
            )
            Text(
                text = stringResource(
                    R.string.settings_roi_mission_compactions,
                    roi.compactionsObserved.toInt(),
                    roi.compactionsAvoided200k.toInt()
                ),
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Muted
            )
            Text(
                text = stringResource(
                    R.string.settings_roi_mission_catches,
                    roi.specCatches.toInt(),
                    roi.fileLockConflictsPrevented.toInt()
                ),
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Muted
            )
            roi.pairedDeltaReviewSavingsPct?.let { deltaPct ->
                Text(
                    text = stringResource(
                        R.string.settings_roi_mission_delta_pct,
                        String.format(Locale.US, "%.1f", deltaPct)
                    ),
                    style = MaterialTheme.typography.labelSmall,
                    color = AkortColors.StateRunning
                )
            }
            if (onOpenTree != null || onOpenThread != null) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    if (onOpenTree != null) {
                        OutlinedButton(
                            onClick = onOpenTree,
                            modifier = Modifier
                                .weight(1f)
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("plan_pr.roi.open_tree.$missionId"),
                            shape = RoundedCornerShape(10.dp)
                        ) {
                            Text(stringResource(R.string.plan_pr_roi_open_tree), color = AkortColors.Ink)
                        }
                    }
                    if (onOpenThread != null) {
                        OutlinedButton(
                            onClick = onOpenThread,
                            modifier = Modifier
                                .weight(1f)
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("plan_pr.roi.open_thread.$missionId"),
                            shape = RoundedCornerShape(10.dp)
                        ) {
                            Text(stringResource(R.string.plan_pr_roi_open_thread), color = AkortColors.Ink)
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun planPrTextFieldColors() = OutlinedTextFieldDefaults.colors(
    focusedContainerColor = AkortColors.Composer,
    unfocusedContainerColor = AkortColors.Composer,
    focusedBorderColor = AkortColors.Focus,
    unfocusedBorderColor = AkortColors.InputEdge,
    focusedTextColor = AkortColors.Ink,
    unfocusedTextColor = AkortColors.Ink
)
