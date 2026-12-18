package dev.akort.ui.inbox

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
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
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.DelegationEfficiencyRecord
import dev.akort.bridge.DocContent
import dev.akort.bridge.DocKind
import dev.akort.bridge.DocMetaRecord
import dev.akort.bridge.DocReadResultRecord
import dev.akort.bridge.DocSectionHitRecord
import dev.akort.bridge.MissionRow
import dev.akort.bridge.MissionRoiSummaryRecord
import dev.akort.bridge.UpdateApplyTarget
import dev.akort.bridge.UpdateChannel
import dev.akort.bridge.UpdateDrainMode
import dev.akort.bridge.UpdatePhase
import dev.akort.bridge.UpdatePolicyRecord
import dev.akort.bridge.UpdateStatusRecord
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens
import java.util.Locale
import kotlinx.coroutines.launch

internal fun formatMicrosUsd(micros: Long): String {
    val dollars = micros.toDouble() / 1_000_000.0
    return String.format(Locale.US, "$%.2f", dollars)
}

internal fun formatTokensCompact(tokens: Long): String = when {
    tokens >= 1_000_000L -> String.format(Locale.US, "%.1fM", tokens.toDouble() / 1_000_000.0)
    tokens >= 1_000L -> String.format(Locale.US, "%.1fk", tokens.toDouble() / 1_000.0)
    else -> tokens.toString()
}

internal fun formatByteSize(bytes: Long): String = when {
    bytes >= 1_048_576L -> String.format(Locale.US, "%.1f MB", bytes.toDouble() / 1_048_576.0)
    bytes >= 1_024L -> String.format(Locale.US, "%.1f KB", bytes.toDouble() / 1_024.0)
    else -> "${bytes} B"
}

@Composable
internal fun docKindLabel(kind: DocKind): String = when (kind) {
    DocKind.Overview -> stringResource(R.string.settings_docs_kind_overview)
    DocKind.Domain -> stringResource(R.string.settings_docs_kind_domain)
    DocKind.Invariant -> stringResource(R.string.settings_docs_kind_invariant)
    DocKind.Decision -> stringResource(R.string.settings_docs_kind_decision)
    DocKind.Runbook -> stringResource(R.string.settings_docs_kind_runbook)
    DocKind.External -> stringResource(R.string.settings_docs_kind_external)
}

@Composable
internal fun updatePhaseLabel(phase: UpdatePhase): String = when (phase) {
    UpdatePhase.Idle -> stringResource(R.string.settings_updates_phase_idle)
    UpdatePhase.Checking -> stringResource(R.string.settings_updates_phase_checking)
    UpdatePhase.Available -> stringResource(R.string.settings_updates_phase_available)
    UpdatePhase.Staging -> stringResource(R.string.settings_updates_phase_staging)
    UpdatePhase.Staged -> stringResource(R.string.settings_updates_phase_staged)
    UpdatePhase.Draining -> stringResource(R.string.settings_updates_phase_draining)
    UpdatePhase.Applying -> stringResource(R.string.settings_updates_phase_applying)
    UpdatePhase.RolledBack -> stringResource(R.string.settings_updates_phase_rolled_back)
    UpdatePhase.Failed -> stringResource(R.string.settings_updates_phase_failed)
}

@Composable
fun RoiUsageSection(
    efficiency: DelegationEfficiencyRecord?,
    missionRoiSummaries: Map<String, MissionRoiSummaryRecord>,
    missions: List<MissionRow>,
    onRefreshMissionRoi: (String) -> Unit,
    modifier: Modifier = Modifier
) {
    val missionTitles = remember(missions) { missions.associate { it.id to "${it.project} · ${it.title}" } }

    Column(
        modifier = modifier
            .fillMaxWidth()
            .testTag("settings.roi.section"),
        verticalArrangement = Arrangement.spacedBy(10.dp)
    ) {
        Text(
            text = stringResource(R.string.settings_roi_section_title),
            style = MaterialTheme.typography.titleMedium,
            color = AkortColors.Ink
        )

        if (efficiency == null && missionRoiSummaries.isEmpty()) {
            Surface(
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("settings.roi.empty"),
                shape = RoundedCornerShape(AkortDimens.CardRadius),
                color = AkortColors.Panel,
                border = BorderStroke(1.dp, AkortColors.CardEdge)
            ) {
                Text(
                    text = stringResource(R.string.settings_roi_empty),
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Muted,
                    modifier = Modifier.padding(14.dp)
                )
            }
            return
        }

        if (efficiency != null) {
            val avgRoundsText = String.format(Locale.US, "%.1f", efficiency.plannedAvgRoundsTenths.toDouble() / 10.0)
            val isCompletePricing = efficiency.hasCostData && efficiency.allSamplesPriced && efficiency.usagePagesComplete

            Surface(
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("settings.roi.efficiency"),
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
                            text = stringResource(R.string.settings_roi_efficiency_title),
                            style = MaterialTheme.typography.titleMedium,
                            color = AkortColors.Ink
                        )
                        SettingsStatusPill(
                            text = stringResource(R.string.settings_roi_savings_pct, efficiency.inputTokenSavingsPct),
                            color = AkortColors.StateRunning,
                            background = AkortColors.Raised
                        )
                    }
                    Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                        Text(
                            text = stringResource(R.string.settings_roi_cost_observed, formatMicrosUsd(efficiency.actualCostMicros)),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Body
                        )
                        Text(
                            text = stringResource(
                                R.string.settings_roi_cost_single_thread,
                                formatMicrosUsd(efficiency.estimatedSingleThreadCostMicros)
                            ),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                    }
                    Text(
                        text = stringResource(
                            R.string.settings_roi_tokens_summary,
                            formatTokensCompact(efficiency.actualTotalTokens),
                            formatTokensCompact(efficiency.actualInputTokens),
                            formatTokensCompact(efficiency.actualCachedTokens)
                        ),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                    Text(
                        text = stringResource(
                            R.string.settings_roi_first_pass,
                            efficiency.plannedFirstPassPct,
                            avgRoundsText,
                            efficiency.adhocFirstPassPct
                        ),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Body
                    )
                    Text(
                        text = stringResource(
                            R.string.settings_roi_quality_counts,
                            efficiency.precodeSpecCatches.toInt(),
                            efficiency.deltaReviewSaves.toInt(),
                            efficiency.fileLockCollisions.toInt()
                        ),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                    Text(
                        text = if (isCompletePricing) {
                            stringResource(
                                R.string.settings_roi_pricing_complete,
                                efficiency.pricedSampleCount.toInt(),
                                efficiency.totalSampleCount.toInt()
                            )
                        } else {
                            stringResource(
                                R.string.settings_roi_pricing_partial,
                                efficiency.pricedSampleCount.toInt(),
                                efficiency.totalSampleCount.toInt()
                            )
                        },
                        style = MaterialTheme.typography.labelSmall,
                        color = if (isCompletePricing) AkortColors.StateRunning else AkortColors.Reconnect
                    )
                }
            }
        }

        missionRoiSummaries.forEach { (missionId, roi) ->
            Surface(
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("settings.roi.mission.$missionId"),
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
                            text = missionTitles[missionId] ?: missionId,
                            style = MaterialTheme.typography.titleMedium,
                            color = AkortColors.Ink,
                            modifier = Modifier.weight(1f)
                        )
                        TextButton(
                            onClick = { onRefreshMissionRoi(missionId) },
                            modifier = Modifier
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("settings.roi.refresh.$missionId")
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
                            R.string.settings_roi_mission_counterfactual,
                            formatMicrosUsd(roi.contextCounterfactualLowMicros),
                            formatMicrosUsd(roi.contextCounterfactualHighMicros),
                            formatMicrosUsd(roi.contextCounterfactualMidMicros)
                        ),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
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
                }
            }
        }
    }
}

@Composable
fun DocsMapSection(
    projectId: String,
    docsIndex: List<DocMetaRecord>,
    staleDocs: List<DocMetaRecord>,
    onRefreshDocs: (String, DocKind?) -> Unit,
    onSearchDocs: suspend (String, String, DocKind?) -> List<DocSectionHitRecord>,
    onReadDoc: suspend (String, String, Boolean, String?) -> DocReadResultRecord?,
    onRefreshStaleDocs: (String) -> Unit,
    modifier: Modifier = Modifier
) {
    val coroutineScope = rememberCoroutineScope()
    var selectedKind by rememberSaveable { mutableStateOf<DocKind?>(null) }
    var searchQuery by rememberSaveable { mutableStateOf("") }
    var searchHits by remember { mutableStateOf<List<DocSectionHitRecord>?>(null) }
    var readerDocId by rememberSaveable { mutableStateOf<String?>(null) }
    var readerTocOnly by rememberSaveable { mutableStateOf(false) }
    var readerRequestSeq by remember { mutableStateOf(0) }
    var readerLoading by remember { mutableStateOf(false) }
    var readerResult by remember { mutableStateOf<DocReadResultRecord?>(null) }
    var readerUnavailable by remember { mutableStateOf(false) }

    val filteredDocs = remember(docsIndex, selectedKind) {
        if (selectedKind == null) docsIndex else docsIndex.filter { it.kind == selectedKind }
    }

    fun closeReader() {
        readerRequestSeq += 1
        readerDocId = null
        readerLoading = false
        readerResult = null
        readerUnavailable = false
    }

    fun openDoc(docId: String, tocOnly: Boolean, section: String? = null) {
        val requestSeq = readerRequestSeq + 1
        readerRequestSeq = requestSeq
        if (projectId.isBlank()) {
            readerDocId = docId
            readerTocOnly = tocOnly
            readerLoading = false
            readerResult = null
            readerUnavailable = true
            return
        }
        readerDocId = docId
        readerTocOnly = tocOnly
        readerLoading = true
        readerResult = null
        readerUnavailable = false
        coroutineScope.launch {
            val loaded = onReadDoc(projectId, docId, tocOnly, section)
            if (readerRequestSeq != requestSeq || readerDocId != docId || readerTocOnly != tocOnly) {
                return@launch
            }
            readerLoading = false
            readerResult = loaded
            readerUnavailable = loaded == null
        }
    }

    Column(
        modifier = modifier
            .fillMaxWidth()
            .testTag("settings.docs.section"),
        verticalArrangement = Arrangement.spacedBy(10.dp)
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically
        ) {
            Text(
                text = stringResource(R.string.settings_docs_section_title),
                style = MaterialTheme.typography.titleMedium,
                color = AkortColors.Ink
            )
            Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                TextButton(
                    enabled = projectId.isNotBlank(),
                    onClick = { onRefreshStaleDocs(projectId) },
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("settings.docs.refresh_stale")
                ) {
                    Text(stringResource(R.string.settings_docs_refresh_stale), color = AkortColors.Reconnect)
                }
                TextButton(
                    enabled = projectId.isNotBlank(),
                    onClick = { onRefreshDocs(projectId, selectedKind) },
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("settings.docs.refresh")
                ) {
                    Text(stringResource(R.string.settings_docs_refresh), color = AkortColors.Accent)
                }
            }
        }

        if (staleDocs.isNotEmpty()) {
            Surface(
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("settings.docs.stale_banner"),
                shape = RoundedCornerShape(12.dp),
                color = AkortColors.Warn,
                border = BorderStroke(1.dp, AkortColors.Reconnect)
            ) {
                Text(
                    text = stringResource(R.string.settings_docs_stale_banner, staleDocs.size),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Reconnect,
                    modifier = Modifier.padding(horizontal = 12.dp, vertical = 8.dp)
                )
            }
        }

        LazyRow(
            modifier = Modifier.testTag("settings.docs.kinds"),
            horizontalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            item {
                FilterChip(
                    selected = selectedKind == null,
                    onClick = {
                        selectedKind = null
                        if (projectId.isNotBlank()) onRefreshDocs(projectId, null)
                    },
                    modifier = Modifier
                        .heightIn(min = AkortDimens.FilterChipHeight)
                        .testTag("settings.docs.kind.All"),
                    label = { Text(stringResource(R.string.settings_docs_kind_all)) },
                    colors = FilterChipDefaults.filterChipColors(
                        selectedContainerColor = AkortColors.Tint,
                        selectedLabelColor = AkortColors.Ink,
                        containerColor = AkortColors.Panel,
                        labelColor = AkortColors.Muted
                    )
                )
            }
            items(DocKind.entries) { kind ->
                FilterChip(
                    selected = selectedKind == kind,
                    onClick = {
                        selectedKind = kind
                        if (projectId.isNotBlank()) onRefreshDocs(projectId, kind)
                    },
                    modifier = Modifier
                        .heightIn(min = AkortDimens.FilterChipHeight)
                        .testTag("settings.docs.kind.${kind.name}"),
                    label = { Text(docKindLabel(kind)) },
                    colors = FilterChipDefaults.filterChipColors(
                        selectedContainerColor = AkortColors.Tint,
                        selectedLabelColor = AkortColors.Ink,
                        containerColor = AkortColors.Panel,
                        labelColor = AkortColors.Muted
                    )
                )
            }
        }

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            OutlinedTextField(
                value = searchQuery,
                onValueChange = { searchQuery = it },
                singleLine = true,
                modifier = Modifier
                    .weight(1f)
                    .testTag("settings.docs.search_input"),
                shape = RoundedCornerShape(AkortDimens.SearchRadius),
                placeholder = { Text(stringResource(R.string.settings_docs_search_placeholder), color = AkortColors.Muted) },
                colors = settingsFieldColors()
            )
            Button(
                enabled = projectId.isNotBlank() && searchQuery.isNotBlank(),
                onClick = {
                    coroutineScope.launch {
                        searchHits = onSearchDocs(projectId, searchQuery.trim(), selectedKind)
                    }
                },
                modifier = Modifier
                    .heightIn(min = AkortDimens.MinTarget)
                    .testTag("settings.docs.search_button"),
                colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                shape = RoundedCornerShape(12.dp)
            ) {
                Text(stringResource(R.string.settings_docs_search_action))
            }
            if (searchHits != null) {
                TextButton(
                    onClick = {
                        searchQuery = ""
                        searchHits = null
                    },
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("settings.docs.search_clear")
                ) {
                    Text(stringResource(R.string.settings_docs_search_clear), color = AkortColors.Muted)
                }
            }
        }

        val currentHits = searchHits
        if (currentHits != null) {
            if (currentHits.isEmpty()) {
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("settings.docs.search_empty"),
                    shape = RoundedCornerShape(AkortDimens.CardRadius),
                    color = AkortColors.Panel,
                    border = BorderStroke(1.dp, AkortColors.CardEdge)
                ) {
                    Text(
                        text = stringResource(R.string.settings_docs_search_empty),
                        style = MaterialTheme.typography.bodyMedium,
                        color = AkortColors.Muted,
                        modifier = Modifier.padding(14.dp)
                    )
                }
            } else {
                currentHits.forEach { hit ->
                    Surface(
                        modifier = Modifier
                            .fillMaxWidth()
                            .clickable { openDoc(hit.docId, tocOnly = false, section = hit.heading) }
                            .testTag("settings.docs.hit.${hit.docId}.${hit.sectionSlug}"),
                        shape = RoundedCornerShape(AkortDimens.CardRadius),
                        color = AkortColors.Panel,
                        border = BorderStroke(1.dp, AkortColors.CardEdge)
                    ) {
                        Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            Text(hit.heading, style = MaterialTheme.typography.titleMedium, color = AkortColors.Ink)
                            Text(hit.snippet, style = MaterialTheme.typography.bodyMedium, color = AkortColors.Body)
                            Text(
                                text = stringResource(R.string.settings_docs_hit_meta, hit.relPath, hit.tokenEstimate.toInt()),
                                style = MaterialTheme.typography.labelSmall,
                                color = AkortColors.Muted
                            )
                        }
                    }
                }
            }
        } else if (filteredDocs.isEmpty()) {
            Surface(
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("settings.docs.empty"),
                shape = RoundedCornerShape(AkortDimens.CardRadius),
                color = AkortColors.Panel,
                border = BorderStroke(1.dp, AkortColors.CardEdge)
            ) {
                Text(
                    text = stringResource(R.string.settings_docs_empty),
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Muted,
                    modifier = Modifier.padding(14.dp)
                )
            }
        } else {
            filteredDocs.forEach { doc ->
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .clickable { openDoc(doc.id, tocOnly = false) }
                        .testTag("settings.docs.item.${doc.id}"),
                    shape = RoundedCornerShape(AkortDimens.CardRadius),
                    color = AkortColors.Panel,
                    border = BorderStroke(1.dp, if (doc.stale) AkortColors.Reconnect else AkortColors.CardEdge)
                ) {
                    Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(
                                text = doc.title,
                                style = MaterialTheme.typography.titleMedium,
                                color = AkortColors.Ink,
                                modifier = Modifier.weight(1f)
                            )
                            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                                SettingsStatusPill(
                                    text = docKindLabel(doc.kind),
                                    color = AkortColors.Accent,
                                    background = AkortColors.Raised
                                )
                                if (doc.stale) {
                                    SettingsStatusPill(
                                        text = stringResource(R.string.settings_docs_stale_pill, doc.staleFiles.size),
                                        color = AkortColors.Reconnect,
                                        background = AkortColors.Warn
                                    )
                                }
                            }
                        }
                        Text(doc.summary, style = MaterialTheme.typography.bodyMedium, color = AkortColors.Body)
                        Text(
                            text = stringResource(
                                R.string.settings_docs_item_meta,
                                doc.relPath,
                                doc.tokenEstimate.toInt(),
                                doc.lastVerifiedCommit
                            ),
                            style = MaterialTheme.typography.labelSmall,
                            color = AkortColors.Muted
                        )
                    }
                }
            }
        }
    }

    val openDocId = readerDocId
    if (openDocId != null) {
        val loaded = readerResult
        AlertDialog(
            onDismissRequest = { closeReader() },
            modifier = Modifier.testTag("settings.docs.reader"),
            containerColor = AkortColors.Palette,
            title = {
                Text(
                    text = loaded?.meta?.title ?: stringResource(R.string.settings_docs_reader_title),
                    color = AkortColors.Ink
                )
            },
            text = {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    if (readerLoading) {
                        Column(
                            modifier = Modifier
                                .fillMaxWidth()
                                .testTag("settings.docs.reader.loading"),
                            verticalArrangement = Arrangement.spacedBy(8.dp)
                        ) {
                            LinearProgressIndicator(
                                modifier = Modifier.fillMaxWidth(),
                                color = AkortColors.Accent,
                                trackColor = AkortColors.Raised
                            )
                            Text(
                                text = stringResource(R.string.settings_docs_reader_loading),
                                style = MaterialTheme.typography.bodyMedium,
                                color = AkortColors.Muted
                            )
                        }
                    } else if (readerUnavailable || loaded == null) {
                        Text(
                            text = stringResource(R.string.settings_docs_reader_unavailable),
                            style = MaterialTheme.typography.bodyMedium,
                            color = AkortColors.Muted,
                            modifier = Modifier.testTag("settings.docs.reader.unavailable")
                        )
                    } else {
                        Text(
                            text = loaded.meta.relPath,
                            style = MaterialTheme.typography.labelSmall,
                            color = AkortColors.Muted
                        )
                        when (val content = loaded.content) {
                            is DocContent.Body -> {
                                Text(
                                    text = content.markdown,
                                    style = MaterialTheme.typography.bodyMedium,
                                    color = AkortColors.Body,
                                    modifier = Modifier.testTag("settings.docs.reader.body")
                                )
                            }
                            is DocContent.Toc -> {
                                Column(
                                    modifier = Modifier.testTag("settings.docs.reader.toc"),
                                    verticalArrangement = Arrangement.spacedBy(6.dp)
                                ) {
                                    content.entries.forEach { entry ->
                                        TextButton(
                                            onClick = { openDoc(openDocId, tocOnly = false, section = entry.heading) },
                                            modifier = Modifier
                                                .fillMaxWidth()
                                                .heightIn(min = AkortDimens.MinTarget)
                                                .testTag("settings.docs.toc.${entry.heading}")
                                        ) {
                                            Text(
                                                text = stringResource(
                                                    R.string.settings_docs_toc_entry,
                                                    entry.heading,
                                                    entry.tokenEstimate.toInt()
                                                ),
                                                color = AkortColors.Accent,
                                                modifier = Modifier.fillMaxWidth()
                                            )
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            },
            dismissButton = {
                TextButton(
                    onClick = { openDoc(openDocId, tocOnly = !readerTocOnly) },
                    modifier = Modifier.testTag("settings.docs.reader.toggle_toc")
                ) {
                    Text(
                        text = stringResource(
                            if (readerTocOnly) R.string.settings_docs_reader_show_body
                            else R.string.settings_docs_reader_show_toc
                        ),
                        color = AkortColors.Accent
                    )
                }
            },
            confirmButton = {
                Button(
                    onClick = { closeReader() },
                    colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink)
                ) {
                    Text(stringResource(R.string.settings_docs_reader_close))
                }
            }
        )
    }
}

@Composable
fun DaemonUpdatesSection(
    updateStatus: UpdateStatusRecord?,
    onRefreshStatus: () -> Unit,
    onCheckForUpdate: (String?) -> Unit,
    onStageUpdate: (String) -> Unit,
    onApplyUpdate: (String, UpdateApplyTarget?, UpdateDrainMode?, Int?) -> Unit,
    onCancelUpdate: (String?) -> Unit,
    onSavePolicy: (UpdatePolicyRecord) -> Unit,
    modifier: Modifier = Modifier
) {
    var selectedTarget by rememberSaveable { mutableStateOf(UpdateApplyTarget.Daemon) }
    var selectedDrainMode by rememberSaveable { mutableStateOf(UpdateDrainMode.WaitActiveTurns) }
    var stagedPolicy by remember(updateStatus?.policy) { mutableStateOf(updateStatus?.policy) }
    var confirmApplyVersion by rememberSaveable { mutableStateOf<String?>(null) }
    var confirmApplyGraceSecs by rememberSaveable { mutableStateOf<Int?>(null) }

    Column(
        modifier = modifier
            .fillMaxWidth()
            .testTag("settings.updates.section"),
        verticalArrangement = Arrangement.spacedBy(10.dp)
    ) {
        Text(
            text = stringResource(R.string.settings_updates_section_title),
            style = MaterialTheme.typography.titleMedium,
            color = AkortColors.Ink
        )

        if (updateStatus == null) {
            Surface(
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("settings.updates.empty"),
                shape = RoundedCornerShape(AkortDimens.CardRadius),
                color = AkortColors.Panel,
                border = BorderStroke(1.dp, AkortColors.CardEdge)
            ) {
                Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        text = stringResource(R.string.settings_updates_empty),
                        style = MaterialTheme.typography.bodyMedium,
                        color = AkortColors.Muted
                    )
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Button(
                            onClick = onRefreshStatus,
                            modifier = Modifier
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("settings.updates.refresh"),
                            colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                            shape = RoundedCornerShape(10.dp)
                        ) {
                            Text(stringResource(R.string.settings_updates_refresh))
                        }
                        Button(
                            onClick = { onCheckForUpdate(null) },
                            modifier = Modifier
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("settings.updates.check"),
                            colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                            shape = RoundedCornerShape(10.dp)
                        ) {
                            Text(stringResource(R.string.settings_updates_check))
                        }
                    }
                }
            }
            return
        }

        val candidate = updateStatus.staged ?: updateStatus.available
        val isCancellable = updateStatus.phase in setOf(
            UpdatePhase.Available,
            UpdatePhase.Staging,
            UpdatePhase.Staged,
            UpdatePhase.Draining,
            UpdatePhase.Applying
        )
        val phaseColor = when (updateStatus.phase) {
            UpdatePhase.Idle -> AkortColors.Muted
            UpdatePhase.Checking, UpdatePhase.Staging, UpdatePhase.Draining, UpdatePhase.Applying -> AkortColors.StateWaiting
            UpdatePhase.Available, UpdatePhase.Staged -> AkortColors.StateRunning
            UpdatePhase.RolledBack -> AkortColors.Reconnect
            UpdatePhase.Failed -> AkortColors.Danger
        }

        Surface(
            modifier = Modifier.fillMaxWidth(),
            shape = RoundedCornerShape(AkortDimens.CardRadius),
            color = AkortColors.Panel,
            border = BorderStroke(1.dp, AkortColors.CardEdge)
        ) {
            Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    Text(
                        text = stringResource(
                            R.string.settings_updates_current,
                            updateStatus.currentVersion,
                            updateStatus.currentSourceSha
                        ),
                        style = MaterialTheme.typography.titleMedium,
                        color = AkortColors.Ink,
                        modifier = Modifier.weight(1f)
                    )
                    SettingsStatusPill(
                        text = updatePhaseLabel(updateStatus.phase),
                        color = phaseColor,
                        background = AkortColors.Raised,
                        modifier = Modifier.testTag("settings.updates.phase")
                    )
                }

                updateStatus.lastError?.let { err ->
                    Text(text = err, style = MaterialTheme.typography.labelMedium, color = AkortColors.Danger)
                }

                updateStatus.progress?.let { progress ->
                    val fraction = if (progress.totalBytes > 0L) {
                        (progress.downloadedBytes.toFloat() / progress.totalBytes.toFloat()).coerceIn(0f, 1f)
                    } else {
                        0f
                    }
                    LinearProgressIndicator(
                        progress = { fraction },
                        modifier = Modifier.fillMaxWidth(),
                        color = AkortColors.Accent,
                        trackColor = AkortColors.Raised
                    )
                    Text(
                        text = stringResource(
                            R.string.settings_updates_progress,
                            formatByteSize(progress.downloadedBytes),
                            formatByteSize(progress.totalBytes)
                        ),
                        style = MaterialTheme.typography.labelSmall,
                        color = AkortColors.Muted
                    )
                }

                if (candidate != null) {
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .background(AkortColors.Raised, RoundedCornerShape(12.dp))
                            .padding(10.dp),
                        verticalArrangement = Arrangement.spacedBy(6.dp)
                    ) {
                        Text(
                            text = stringResource(
                                R.string.settings_updates_candidate,
                                candidate.version,
                                candidate.target,
                                formatByteSize(candidate.sizeBytes)
                            ),
                            style = MaterialTheme.typography.titleMedium,
                            color = AkortColors.Ink
                        )
                        Text(candidate.changelog, style = MaterialTheme.typography.bodyMedium, color = AkortColors.Body)

                        Text(
                            text = stringResource(R.string.settings_updates_target_label),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            UpdateApplyTarget.entries.forEach { target ->
                                FilterChip(
                                    selected = selectedTarget == target,
                                    onClick = { selectedTarget = target },
                                    modifier = Modifier
                                        .heightIn(min = AkortDimens.FilterChipHeight)
                                        .testTag("settings.updates.target.${target.name}"),
                                    label = {
                                        Text(
                                            stringResource(
                                                if (target == UpdateApplyTarget.Daemon) R.string.settings_updates_target_daemon
                                                else R.string.settings_updates_target_desktop
                                            )
                                        )
                                    },
                                    colors = FilterChipDefaults.filterChipColors(
                                        selectedContainerColor = AkortColors.Tint,
                                        selectedLabelColor = AkortColors.Ink,
                                        containerColor = AkortColors.Panel,
                                        labelColor = AkortColors.Muted
                                    )
                                )
                            }
                        }

                        Text(
                            text = stringResource(R.string.settings_updates_drain_label),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            UpdateDrainMode.entries.forEach { drainMode ->
                                FilterChip(
                                    selected = selectedDrainMode == drainMode,
                                    onClick = { selectedDrainMode = drainMode },
                                    modifier = Modifier
                                        .heightIn(min = AkortDimens.FilterChipHeight)
                                        .testTag("settings.updates.drain.${drainMode.name}"),
                                    label = {
                                        Text(
                                            stringResource(
                                                if (drainMode == UpdateDrainMode.WaitActiveTurns) R.string.settings_updates_drain_wait
                                                else R.string.settings_updates_drain_hibernate
                                            )
                                        )
                                    },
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
                }

                Row(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.fillMaxWidth()) {
                    Button(
                        onClick = { onCheckForUpdate(updateStatus.policy?.manifestUrl) },
                        modifier = Modifier
                            .weight(1f)
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("settings.updates.check"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                        shape = RoundedCornerShape(10.dp)
                    ) {
                        Text(stringResource(R.string.settings_updates_check))
                    }
                    if (updateStatus.available != null &&
                        updateStatus.phase != UpdatePhase.Staged &&
                        updateStatus.phase != UpdatePhase.Applying
                    ) {
                        Button(
                            onClick = { onStageUpdate(updateStatus.available.version) },
                            modifier = Modifier
                                .weight(1f)
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("settings.updates.stage"),
                            colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Accent),
                            shape = RoundedCornerShape(10.dp)
                        ) {
                            Text(stringResource(R.string.settings_updates_stage))
                        }
                    }
                }

                if (candidate != null && updateStatus.phase != UpdatePhase.Applying) {
                    Button(
                        onClick = {
                            confirmApplyVersion = candidate.version
                            confirmApplyGraceSecs = updateStatus.policy?.drainGraceSecs
                        },
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("settings.updates.apply"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.StateRunning),
                        shape = RoundedCornerShape(10.dp)
                    ) {
                        Text(stringResource(R.string.settings_updates_apply))
                    }
                }

                if (isCancellable) {
                    Button(
                        onClick = { onCancelUpdate(candidate?.version) },
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("settings.updates.cancel"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Danger),
                        shape = RoundedCornerShape(10.dp)
                    ) {
                        Text(stringResource(R.string.settings_updates_cancel))
                    }
                }

                stagedPolicy?.let { policy ->
                    Column(
                        modifier = Modifier
                            .fillMaxWidth()
                            .background(AkortColors.Raised, RoundedCornerShape(12.dp))
                            .padding(10.dp),
                        verticalArrangement = Arrangement.spacedBy(8.dp)
                    ) {
                        Text(
                            text = stringResource(R.string.settings_updates_policy_title),
                            style = MaterialTheme.typography.titleMedium,
                            color = AkortColors.Ink
                        )
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(
                                text = stringResource(R.string.settings_updates_policy_auto_check),
                                style = MaterialTheme.typography.bodyMedium,
                                color = AkortColors.Body
                            )
                            Switch(
                                checked = policy.autoCheck,
                                onCheckedChange = { stagedPolicy = policy.copy(autoCheck = it) },
                                modifier = Modifier.testTag("settings.updates.policy.auto_check"),
                                colors = SwitchDefaults.colors(
                                    checkedThumbColor = AkortColors.OnPrimary,
                                    checkedTrackColor = AkortColors.Primary,
                                    uncheckedThumbColor = AkortColors.Muted,
                                    uncheckedTrackColor = AkortColors.Panel
                                )
                            )
                        }
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(
                                text = stringResource(R.string.settings_updates_policy_auto_stage),
                                style = MaterialTheme.typography.bodyMedium,
                                color = AkortColors.Body
                            )
                            Switch(
                                checked = policy.autoStage,
                                onCheckedChange = { stagedPolicy = policy.copy(autoStage = it) },
                                modifier = Modifier.testTag("settings.updates.policy.auto_stage"),
                                colors = SwitchDefaults.colors(
                                    checkedThumbColor = AkortColors.OnPrimary,
                                    checkedTrackColor = AkortColors.Primary,
                                    uncheckedThumbColor = AkortColors.Muted,
                                    uncheckedTrackColor = AkortColors.Panel
                                )
                            )
                        }
                        Text(
                            text = stringResource(R.string.settings_updates_policy_channel_label),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            UpdateChannel.entries.forEach { channel ->
                                FilterChip(
                                    selected = policy.channel == channel,
                                    onClick = { stagedPolicy = policy.copy(channel = channel) },
                                    modifier = Modifier
                                        .heightIn(min = AkortDimens.FilterChipHeight)
                                        .testTag("settings.updates.policy.channel.${channel.name}"),
                                    label = {
                                        Text(
                                            stringResource(
                                                if (channel == UpdateChannel.Stable) R.string.settings_updates_policy_channel_stable
                                                else R.string.settings_updates_policy_channel_beta
                                            )
                                        )
                                    },
                                    colors = FilterChipDefaults.filterChipColors(
                                        selectedContainerColor = AkortColors.Tint,
                                        selectedLabelColor = AkortColors.Ink,
                                        containerColor = AkortColors.Panel,
                                        labelColor = AkortColors.Muted
                                    )
                                )
                            }
                        }
                        Button(
                            onClick = { onSavePolicy(policy) },
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("settings.updates.policy.save"),
                            colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                            shape = RoundedCornerShape(10.dp)
                        ) {
                            Text(stringResource(R.string.settings_updates_policy_save))
                        }
                    }
                }
            }
        }
    }

    confirmApplyVersion?.let { version ->
        val targetLabel = stringResource(
            if (selectedTarget == UpdateApplyTarget.Daemon) R.string.settings_updates_target_daemon
            else R.string.settings_updates_target_desktop
        )
        val drainLabel = stringResource(
            if (selectedDrainMode == UpdateDrainMode.WaitActiveTurns) R.string.settings_updates_drain_wait
            else R.string.settings_updates_drain_hibernate
        )
        AlertDialog(
            onDismissRequest = {
                confirmApplyVersion = null
                confirmApplyGraceSecs = null
            },
            containerColor = AkortColors.Palette,
            title = { Text(stringResource(R.string.settings_updates_apply_dialog_title), color = AkortColors.Ink) },
            text = {
                Text(
                    text = stringResource(
                        R.string.settings_updates_apply_dialog_message,
                        version,
                        targetLabel,
                        drainLabel
                    ),
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Body
                )
            },
            dismissButton = {
                TextButton(onClick = {
                    confirmApplyVersion = null
                    confirmApplyGraceSecs = null
                }) {
                    Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        onApplyUpdate(
                            version,
                            selectedTarget,
                            selectedDrainMode,
                            confirmApplyGraceSecs
                        )
                        confirmApplyVersion = null
                        confirmApplyGraceSecs = null
                    },
                    modifier = Modifier.testTag("settings.updates.apply_confirm"),
                    colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary)
                ) {
                    Text(stringResource(R.string.settings_updates_apply_confirm))
                }
            }
        )
    }
}
