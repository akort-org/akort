package dev.akort.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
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
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.ChevronRight
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.AkortUiState
import dev.akort.bridge.CapabilitySupport
import dev.akort.bridge.HarnessCapabilityRow
import dev.akort.bridge.PairedHostRecord
import dev.akort.ffi.MobilePairedDevice
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens
import dev.akort.ui.inbox.DaemonUpdatesSection
import dev.akort.ui.inbox.DocsMapSection
import dev.akort.ui.inbox.EnableRelayDialog
import dev.akort.ui.inbox.EnableTunnelDialog
import dev.akort.ui.inbox.ForgetHostDialog
import dev.akort.ui.inbox.PairMachineDialog
import dev.akort.ui.inbox.PairedHostCard
import dev.akort.ui.inbox.PendingPairingCard
import dev.akort.ui.inbox.RoiUsageSection
import dev.akort.ui.inbox.SettingsActions
import dev.akort.ui.inbox.SettingsErrorBanner

@Composable
fun SettingsScreen(
    state: AkortUiState,
    onOpenAccounts: () -> Unit,
    actions: SettingsActions = SettingsActions(),
    onRevokeDevice: (String) -> Unit = {},
    onRefreshPairedDevices: () -> Unit = {}
) {
    var showPairingDialog by rememberSaveable { mutableStateOf(false) }
    var relayTargetHost by remember { mutableStateOf<PairedHostRecord?>(null) }
    var tunnelTargetHost by remember { mutableStateOf<PairedHostRecord?>(null) }
    var forgetTarget by remember { mutableStateOf<Pair<String, String>?>(null) }
    var revokeDeviceTarget by remember { mutableStateOf<MobilePairedDevice?>(null) }

    val machinesById = remember(state.machines) { state.machines.associateBy { it.id } }
    val activeProjectId = state.missions.firstOrNull()?.project.orEmpty()
    val lowMemoryLabel = stringResource(R.string.settings_capability_low_memory)
    val capabilityColumns = remember(lowMemoryLabel) {
        if (HarnessCapabilityRow.orderedColumns.size >= 9) {
            HarnessCapabilityRow.orderedColumns
        } else {
            HarnessCapabilityRow.orderedColumns + lowMemoryLabel
        }
    }

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(AkortColors.Bg)
            .padding(horizontal = AkortDimens.SideGutter)
            .testTag("settings.list"),
        verticalArrangement = Arrangement.spacedBy(12.dp)
    ) {
        item {
            Text(
                text = stringResource(R.string.tab_settings),
                style = MaterialTheme.typography.titleLarge,
                color = AkortColors.Ink,
                modifier = Modifier.padding(top = 16.dp)
            )
        }

        state.lastBridgeError?.let { errorMessage ->
            item {
                SettingsErrorBanner(message = errorMessage)
            }
        }

        item {
            Surface(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = AkortDimens.MinTarget)
                    .clickable(onClick = onOpenAccounts)
                    .testTag("settings.routing_accounts.link"),
                shape = RoundedCornerShape(AkortDimens.CardRadius),
                color = AkortColors.Panel,
                border = BorderStroke(1.dp, AkortColors.CardEdge)
            ) {
                Row(
                    modifier = Modifier.padding(14.dp),
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    Column(modifier = Modifier.weight(1f)) {
                        Text(
                            text = stringResource(R.string.settings_routing_accounts),
                            style = MaterialTheme.typography.titleMedium,
                            color = AkortColors.Ink
                        )
                        Text(
                            text = stringResource(R.string.settings_routing_accounts_subtitle),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                    }
                    Icon(Icons.Outlined.ChevronRight, contentDescription = null, tint = AkortColors.Muted)
                }
            }
        }

        item {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Text(
                    text = stringResource(R.string.settings_paired_hosts_title),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink,
                    modifier = Modifier.weight(1f)
                )
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
                    TextButton(
                        onClick = actions.onRefreshPairedHosts,
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("settings.hosts.refresh")
                    ) {
                        Text(stringResource(R.string.settings_refresh_hosts), color = AkortColors.Accent)
                    }
                    Button(
                        onClick = { showPairingDialog = true },
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("settings.pair_machine.button"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary),
                        shape = RoundedCornerShape(12.dp)
                    ) {
                        Text(stringResource(R.string.settings_pair_machine))
                    }
                }
            }
        }

        state.pendingPairing?.let { pending ->
            item(key = "pending_pairing_${pending.pendingId}") {
                PendingPairingCard(
                    pending = pending,
                    onConfirm = actions.onConfirmPairing,
                    onReject = actions.onRejectPairing
                )
            }
        }

        if (state.pairedHosts.isEmpty()) {
            item {
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("settings.hosts.empty"),
                    shape = RoundedCornerShape(AkortDimens.CardRadius),
                    color = AkortColors.Panel,
                    border = BorderStroke(1.dp, AkortColors.CardEdge)
                ) {
                    Text(
                        text = stringResource(R.string.settings_paired_hosts_empty),
                        style = MaterialTheme.typography.bodyMedium,
                        color = AkortColors.Muted,
                        modifier = Modifier.padding(14.dp)
                    )
                }
            }
        } else {
            items(state.pairedHosts, key = { "host_${it.envId}" }) { host ->
                val linkedMachine = machinesById[host.envId]
                PairedHostCard(
                    host = host,
                    linkedMachine = linkedMachine,
                    onConnect = actions.onConnectHost,
                    onRequestEnableRelay = { relayTargetHost = it },
                    onDisableRelay = actions.onDisableCoordination,
                    onRequestEnableTunnel = { tunnelTargetHost = it },
                    onDisableTunnel = actions.onDisableDirectPublic,
                    onSetRouteOrder = actions.onSetRouteOrder,
                    onRequestForget = { forgetTarget = it.envId to (linkedMachine?.name ?: it.envId) },
                    onFetchRetiredIntents = actions.onFetchRetiredIntents,
                    onDiscardRetiredIntents = actions.onDiscardRetiredIntents
                )
            }
        }

        if (state.machines.isNotEmpty()) {
            item {
                Text(
                    text = stringResource(R.string.settings_environments),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink
                )
            }

            items(state.machines, key = { "machine_${it.id}" }) { machine ->
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("settings.machine.${machine.id}"),
                    shape = RoundedCornerShape(AkortDimens.CardRadius),
                    color = AkortColors.Panel,
                    border = BorderStroke(1.dp, if (machine.isCurrent) AkortColors.Focus else AkortColors.CardEdge)
                ) {
                    Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Row(modifier = Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
                            Text(
                                text = stringResource(R.string.settings_machine_title, machine.name, machine.transport.label),
                                style = MaterialTheme.typography.titleMedium,
                                color = AkortColors.Ink
                            )
                            Text(
                                text = stringResource(R.string.settings_machine_latency, machine.latencyMs),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Muted
                            )
                        }
                        Text(
                            text = stringResource(
                                R.string.settings_machine_meta,
                                machine.loadSummary,
                                machine.activeRoots,
                                machine.lastContact
                            ),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(
                                text = stringResource(R.string.settings_machine_stale, machine.staleInterval),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Tertiary
                            )
                            Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                                TextButton(
                                    onClick = { actions.onConnectHost(machine.id) },
                                    modifier = Modifier
                                        .heightIn(min = AkortDimens.MinTarget)
                                        .testTag("settings.machine.connect.${machine.id}")
                                ) {
                                    Text(
                                        text = stringResource(
                                            if (machine.isCurrent) R.string.settings_host_connected
                                            else R.string.settings_host_connect
                                        ),
                                        color = AkortColors.Accent
                                    )
                                }
                                TextButton(
                                    onClick = { forgetTarget = machine.id to machine.name },
                                    modifier = Modifier
                                        .heightIn(min = AkortDimens.MinTarget)
                                        .testTag("settings.machine.forget.${machine.id}")
                                ) {
                                    Text(stringResource(R.string.settings_host_forget), color = AkortColors.Danger)
                                }
                            }
                        }
                    }
                }
            }
        }

        item {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("settings.devices.section"),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = stringResource(R.string.settings_paired_devices_title),
                        style = MaterialTheme.typography.titleMedium,
                        color = AkortColors.Ink
                    )
                    Text(
                        text = pluralStringResource(
                            R.plurals.paired_devices_count,
                            state.pairedDevices.size,
                            state.pairedDevices.size
                        ),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted,
                        modifier = Modifier.testTag("settings.devices.count")
                    )
                }
                TextButton(
                    onClick = onRefreshPairedDevices,
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("settings.devices.refresh")
                ) {
                    Text(stringResource(R.string.settings_paired_devices_refresh), color = AkortColors.Accent)
                }
            }
        }

        if (state.isEnvironmentDisconnected) {
            item {
                Text(
                    text = stringResource(R.string.settings_device_revoke_offline),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Reconnect,
                    modifier = Modifier.testTag("settings.devices.offline_hint")
                )
            }
        }

        if (state.pairedDevices.isEmpty()) {
            item {
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("settings.devices.empty"),
                    shape = RoundedCornerShape(AkortDimens.CardRadius),
                    color = AkortColors.Panel,
                    border = BorderStroke(1.dp, AkortColors.CardEdge)
                ) {
                    Text(
                        text = stringResource(R.string.settings_paired_devices_empty),
                        style = MaterialTheme.typography.bodyMedium,
                        color = AkortColors.Muted,
                        modifier = Modifier.padding(14.dp)
                    )
                }
            }
        } else {
            items(state.pairedDevices, key = { "device_${it.id}" }) { device ->
                val displayLabel = device.label.ifBlank { device.id }
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("settings.device.${device.id}"),
                    shape = RoundedCornerShape(AkortDimens.CardRadius),
                    color = AkortColors.Panel,
                    border = BorderStroke(1.dp, if (device.revoked) AkortColors.Hairline else AkortColors.CardEdge)
                ) {
                    Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(
                                text = displayLabel,
                                style = MaterialTheme.typography.titleMedium,
                                color = AkortColors.Ink,
                                modifier = Modifier.weight(1f)
                            )
                            Text(
                                text = stringResource(
                                    if (device.revoked) R.string.settings_device_status_revoked
                                    else R.string.settings_device_status_active
                                ),
                                style = MaterialTheme.typography.labelSmall,
                                color = if (device.revoked) AkortColors.Danger else AkortColors.StateRunning,
                                modifier = Modifier.testTag("settings.device.status.${device.id}")
                            )
                        }
                        Text(
                            text = stringResource(R.string.settings_device_meta, device.platformKey, device.principalId),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                        Row(
                            modifier = Modifier.fillMaxWidth(),
                            horizontalArrangement = Arrangement.SpaceBetween,
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            Text(
                                text = stringResource(R.string.settings_device_id, device.id),
                                style = MaterialTheme.typography.labelSmall,
                                color = AkortColors.Tertiary,
                                modifier = Modifier.weight(1f)
                            )
                            TextButton(
                                onClick = { revokeDeviceTarget = device },
                                enabled = !device.revoked && !state.isEnvironmentDisconnected,
                                modifier = Modifier
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("settings.device.revoke.${device.id}")
                            ) {
                                Text(
                                    text = stringResource(
                                        if (device.revoked) R.string.settings_device_status_revoked
                                        else R.string.settings_revoke_device
                                    ),
                                    color = if (!device.revoked && !state.isEnvironmentDisconnected) AkortColors.Danger else AkortColors.Disabled
                                )
                            }
                        }
                    }
                }
            }
        }

        item {
            RoiUsageSection(
                efficiency = state.delegationEfficiency,
                missionRoiSummaries = state.missionRoiSummaries,
                missions = state.missions,
                onRefreshMissionRoi = actions.onRefreshMissionRoi
            )
        }

        item {
            DocsMapSection(
                projectId = activeProjectId,
                docsIndex = state.docsIndex,
                staleDocs = state.staleDocs,
                onRefreshDocs = actions.onRefreshDocs,
                onSearchDocs = actions.onSearchDocs,
                onReadDoc = actions.onReadDoc,
                onRefreshStaleDocs = actions.onRefreshStaleDocs
            )
        }

        item {
            DaemonUpdatesSection(
                updateStatus = state.updateStatus,
                onRefreshStatus = actions.onRefreshUpdateStatus,
                onCheckForUpdate = actions.onCheckForUpdate,
                onStageUpdate = actions.onStageUpdate,
                onApplyUpdate = actions.onApplyUpdate,
                onCancelUpdate = actions.onCancelUpdate,
                onSavePolicy = actions.onSaveUpdatePolicy
            )
        }

        item {
            Text(
                text = stringResource(R.string.settings_capability_matrix),
                style = MaterialTheme.typography.titleMedium,
                color = AkortColors.Ink
            )
        }

        items(state.capabilities, key = { "cap_${it.id}" }) { row ->
            Surface(
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("settings.capability.${row.id}"),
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
                        Text(row.name, style = MaterialTheme.typography.titleMedium, color = AkortColors.Ink)
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically) {
                            Text(row.statusLabel, style = MaterialTheme.typography.labelMedium, color = AkortColors.Muted)
                            TextButton(
                                onClick = { actions.onRefreshHarnessCapabilities(row.id) },
                                modifier = Modifier
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("settings.capability.refresh.${row.id}")
                            ) {
                                Text(stringResource(R.string.settings_capability_refresh), color = AkortColors.Accent)
                            }
                        }
                    }
                    capabilityColumns.forEachIndexed { index, col ->
                        val support = row.fields.getOrElse(index) { CapabilitySupport.Unknown }
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .semantics(mergeDescendants = true) {}
                                .testTag("settings.capability.${row.id}.col.$index"),
                            horizontalArrangement = Arrangement.SpaceBetween
                        ) {
                            Text(col, style = MaterialTheme.typography.labelMedium, color = AkortColors.Muted)
                            Text(
                                text = stringResource(R.string.settings_capability_support, support.glyph, support.accessibleLabel),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Body
                            )
                        }
                    }
                }
            }
        }

        item { Spacer(Modifier.height(16.dp)) }
    }

    if (showPairingDialog) {
        PairMachineDialog(
            onDismiss = { showPairingDialog = false },
            onBeginQr = actions.onBeginPairingQr,
            onBeginTyped = actions.onBeginPairingTyped
        )
    }

    relayTargetHost?.let { host ->
        EnableRelayDialog(
            host = host,
            onDismiss = { relayTargetHost = null },
            onConfirm = actions.onEnableCoordination
        )
    }

    tunnelTargetHost?.let { host ->
        EnableTunnelDialog(
            host = host,
            onDismiss = { tunnelTargetHost = null },
            onConfirm = actions.onEnableDirectPublic
        )
    }

    forgetTarget?.let { (envId, displayName) ->
        ForgetHostDialog(
            envId = envId,
            displayName = displayName,
            onDismiss = { forgetTarget = null },
            onConfirm = actions.onForgetHost
        )
    }

    revokeDeviceTarget?.let { device ->
        val displayLabel = device.label.ifBlank { device.id }
        AlertDialog(
            onDismissRequest = { revokeDeviceTarget = null },
            modifier = Modifier.testTag("settings.device.revoke_dialog"),
            containerColor = AkortColors.Palette,
            title = {
                Text(
                    text = stringResource(R.string.settings_device_revoke_dialog_title),
                    color = AkortColors.Ink
                )
            },
            text = {
                Text(
                    text = stringResource(R.string.settings_device_revoke_dialog_message, displayLabel, device.id),
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Body
                )
            },
            dismissButton = {
                TextButton(onClick = { revokeDeviceTarget = null }) {
                    Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        onRevokeDevice(device.id)
                        revokeDeviceTarget = null
                    },
                    modifier = Modifier.testTag("settings.device.revoke_confirm"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Danger,
                        contentColor = AkortColors.Bg
                    )
                ) {
                    Text(stringResource(R.string.settings_device_revoke_confirm))
                }
            }
        )
    }
}
