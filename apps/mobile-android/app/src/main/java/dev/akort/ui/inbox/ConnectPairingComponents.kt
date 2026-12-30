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
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.ArrowDownward
import androidx.compose.material.icons.outlined.ArrowUpward
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CheckboxDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.DocKind
import dev.akort.bridge.DocReadResultRecord
import dev.akort.bridge.DocSectionHitRecord
import dev.akort.bridge.HostStatus
import dev.akort.bridge.PairedHostRecord
import dev.akort.bridge.PendingOutboxItem
import dev.akort.bridge.PendingPairingRecord
import dev.akort.bridge.RouteKind
import dev.akort.bridge.RouteMode
import dev.akort.bridge.SovereignMachine
import dev.akort.bridge.UpdateApplyTarget
import dev.akort.bridge.UpdateDrainMode
import dev.akort.bridge.UpdatePolicyRecord
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens

data class SettingsActions(
    val onConnectHost: (String) -> Unit = {},
    val onRefreshPairedHosts: () -> Unit = {},
    val onBeginPairingQr: (String, String) -> Unit = { _, _ -> },
    val onBeginPairingTyped: (String, String) -> Unit = { _, _ -> },
    val onConfirmPairing: (String) -> Unit = {},
    val onRejectPairing: (String) -> Unit = {},
    val onForgetHost: (String) -> Unit = {},
    val onEnableCoordination: (String, String) -> Unit = { _, _ -> },
    val onDisableCoordination: (String) -> Unit = {},
    val onEnableDirectPublic: (String, String, List<String>, Boolean) -> Unit = { _, _, _, _ -> },
    val onDisableDirectPublic: (String) -> Unit = {},
    val onSetRouteOrder: (String, List<RouteMode>) -> Unit = { _, _ -> },
    val onRefreshMissionRoi: (String) -> Unit = {},
    val onRefreshDocs: (String, DocKind?) -> Unit = { _, _ -> },
    val onSearchDocs: suspend (String, String, DocKind?) -> List<DocSectionHitRecord> = { _, _, _ -> emptyList() },
    val onReadDoc: suspend (String, String, Boolean, String?) -> DocReadResultRecord? = { _, _, _, _ -> null },
    val onRefreshStaleDocs: (String) -> Unit = {},
    val onRefreshUpdateStatus: () -> Unit = {},
    val onCheckForUpdate: (String?) -> Unit = {},
    val onStageUpdate: (String) -> Unit = {},
    val onApplyUpdate: (String, UpdateApplyTarget?, UpdateDrainMode?, Int?) -> Unit = { _, _, _, _ -> },
    val onCancelUpdate: (String?) -> Unit = {},
    val onSaveUpdatePolicy: (UpdatePolicyRecord) -> Unit = {},
    val onRefreshHarnessCapabilities: (String) -> Unit = {},
    val onFetchRetiredIntents: suspend (String) -> Result<List<PendingOutboxItem>> = { Result.success(emptyList()) },
    val onDiscardRetiredIntents: (String, List<String>) -> Unit = { _, _ -> }
) {
    companion object {
        fun from(viewModel: AkortMobileViewModel): SettingsActions = SettingsActions(
            onConnectHost = viewModel::connectHost,
            onRefreshPairedHosts = viewModel::refreshPairedHosts,
            onBeginPairingQr = viewModel::beginPairingQr,
            onBeginPairingTyped = viewModel::beginPairingTyped,
            onConfirmPairing = viewModel::confirmPairing,
            onRejectPairing = viewModel::rejectPairing,
            onForgetHost = viewModel::forgetHost,
            onEnableCoordination = viewModel::enableCoordination,
            onDisableCoordination = viewModel::disableCoordination,
            onEnableDirectPublic = viewModel::enableDirectPublic,
            onDisableDirectPublic = viewModel::disableDirectPublic,
            onSetRouteOrder = viewModel::setRouteOrder,
            onRefreshMissionRoi = viewModel::refreshMissionRoi,
            onRefreshDocs = viewModel::refreshDocs,
            onSearchDocs = viewModel::searchDocs,
            onReadDoc = viewModel::readDoc,
            onRefreshStaleDocs = viewModel::refreshStaleDocs,
            onRefreshUpdateStatus = viewModel::refreshUpdateStatus,
            onCheckForUpdate = viewModel::checkForUpdate,
            onStageUpdate = viewModel::stageUpdate,
            onApplyUpdate = viewModel::applyUpdate,
            onCancelUpdate = viewModel::cancelUpdate,
            onSaveUpdatePolicy = viewModel::saveUpdatePolicy,
            onRefreshHarnessCapabilities = viewModel::refreshHarnessCapabilities,
            onFetchRetiredIntents = viewModel::fetchRetiredIntents,
            onDiscardRetiredIntents = viewModel::discardRetiredIntents
        )
    }
}

private enum class PairingInputMode {
    Qr,
    Typed
}

@Composable
internal fun routeModeLabel(mode: RouteMode): String = when (mode) {
    RouteMode.Direct -> stringResource(R.string.settings_mode_direct)
    RouteMode.Coordination -> stringResource(R.string.settings_mode_coordination)
    RouteMode.DirectPublic -> stringResource(R.string.settings_mode_direct_public)
}

@Composable
internal fun routeKindLabel(kind: RouteKind): String = when (kind) {
    RouteKind.DirectTls -> stringResource(R.string.settings_route_kind_direct_tls)
    RouteKind.MeshNoise -> stringResource(R.string.settings_route_kind_mesh_noise)
    RouteKind.Coord -> stringResource(R.string.settings_route_kind_coord)
}

@Composable
internal fun hostStatusLabel(status: HostStatus): String = when (status) {
    HostStatus.Ready -> stringResource(R.string.settings_host_status_ready)
    HostStatus.ReconfirmRequired -> stringResource(R.string.settings_host_status_reconfirm)
}

@Composable
fun SettingsErrorBanner(
    message: String,
    modifier: Modifier = Modifier
) {
    Surface(
        modifier = modifier
            .fillMaxWidth()
            .testTag("settings.error_banner"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Warn,
        border = BorderStroke(1.dp, AkortColors.Danger)
    ) {
        Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(
                text = stringResource(R.string.settings_error_banner_title),
                style = MaterialTheme.typography.titleMedium,
                color = AkortColors.Danger
            )
            Text(
                text = message,
                style = MaterialTheme.typography.bodyMedium,
                color = AkortColors.Ink
            )
        }
    }
}

@Composable
fun PendingPairingCard(
    pending: PendingPairingRecord,
    onConfirm: (String) -> Unit,
    onReject: (String) -> Unit,
    modifier: Modifier = Modifier
) {
    Surface(
        modifier = modifier
            .fillMaxWidth()
            .testTag("settings.pairing.pending"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, AkortColors.Focus)
    ) {
        Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(
                text = stringResource(R.string.settings_pairing_pending_title),
                style = MaterialTheme.typography.titleMedium,
                color = AkortColors.Ink
            )
            Text(
                text = pending.envId,
                style = MaterialTheme.typography.labelSmall,
                color = AkortColors.Accent
            )
            Text(
                text = pending.address?.let { stringResource(R.string.settings_host_address, it) }
                    ?: stringResource(R.string.settings_host_address_none),
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Body
            )
            Text(
                text = stringResource(R.string.settings_host_fingerprints, pending.deviceFingerprint, pending.originFingerprint),
                style = MaterialTheme.typography.labelSmall,
                color = AkortColors.Muted
            )
            pending.spkiFingerprint?.let { spki ->
                Text(
                    text = stringResource(R.string.settings_host_spki, spki),
                    style = MaterialTheme.typography.labelSmall,
                    color = AkortColors.Muted
                )
            }
            if (pending.grantedScopes.isNotEmpty()) {
                Text(
                    text = stringResource(R.string.settings_host_scopes, pending.grantedScopes.joinToString(", ")),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Body
                )
            }
            if (pending.originKeyChanged) {
                Text(
                    text = stringResource(R.string.settings_pairing_key_changed),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Danger
                )
            }
            if (pending.replacesExisting) {
                Text(
                    text = stringResource(R.string.settings_pairing_replaces_existing),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Reconnect
                )
            }
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(10.dp)
            ) {
                Button(
                    onClick = { onReject(pending.pendingId) },
                    modifier = Modifier
                        .weight(1f)
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("settings.pairing.reject"),
                    colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Danger),
                    shape = RoundedCornerShape(12.dp)
                ) {
                    Text(stringResource(R.string.settings_pairing_reject))
                }
                Button(
                    onClick = { onConfirm(pending.pendingId) },
                    modifier = Modifier
                        .weight(1f)
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("settings.pairing.confirm"),
                    colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary),
                    shape = RoundedCornerShape(12.dp)
                ) {
                    Text(stringResource(R.string.settings_pairing_confirm))
                }
            }
        }
    }
}

@Composable
fun PairedHostCard(
    host: PairedHostRecord,
    linkedMachine: SovereignMachine?,
    onConnect: (String) -> Unit,
    onRequestEnableRelay: (PairedHostRecord) -> Unit,
    onDisableRelay: (String) -> Unit,
    onRequestEnableTunnel: (PairedHostRecord) -> Unit,
    onDisableTunnel: (String) -> Unit,
    onSetRouteOrder: (String, List<RouteMode>) -> Unit,
    onRequestForget: (PairedHostRecord) -> Unit,
    onFetchRetiredIntents: suspend (String) -> Result<List<PendingOutboxItem>> = { Result.success(emptyList()) },
    onDiscardRetiredIntents: (String, List<String>) -> Unit = { _, _ -> },
    modifier: Modifier = Modifier
) {
    val isCurrent = linkedMachine?.isCurrent == true
    val statusColor = when (host.status) {
        HostStatus.Ready -> AkortColors.StateRunning
        HostStatus.ReconfirmRequired -> AkortColors.Reconnect
    }

    Surface(
        modifier = modifier
            .fillMaxWidth()
            .testTag("settings.host.${host.envId}"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, if (isCurrent) AkortColors.Focus else AkortColors.CardEdge)
    ) {
        Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween,
                verticalAlignment = Alignment.CenterVertically
            ) {
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = linkedMachine?.name ?: host.envId,
                        style = MaterialTheme.typography.titleMedium,
                        color = AkortColors.Ink
                    )
                    Text(
                        text = host.envId,
                        style = MaterialTheme.typography.labelSmall,
                        color = AkortColors.Muted
                    )
                }
                Row(horizontalArrangement = Arrangement.spacedBy(6.dp), verticalAlignment = Alignment.CenterVertically) {
                    if (isCurrent) {
                        SettingsStatusPill(
                            text = stringResource(R.string.settings_host_current),
                            color = AkortColors.Accent,
                            background = AkortColors.Tint
                        )
                    }
                    SettingsStatusPill(
                        text = hostStatusLabel(host.status),
                        color = statusColor,
                        background = AkortColors.Raised
                    )
                }
            }

            Text(
                text = host.address?.let { stringResource(R.string.settings_host_address, it) }
                    ?: stringResource(R.string.settings_host_address_none),
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Body
            )
            Text(
                text = stringResource(R.string.settings_host_fingerprints, host.deviceFingerprint, host.originFingerprint),
                style = MaterialTheme.typography.labelSmall,
                color = AkortColors.Muted
            )
            if (host.scopes.isNotEmpty()) {
                Text(
                    text = stringResource(R.string.settings_host_scopes, host.scopes.joinToString(", ")),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Tertiary
                )
            }

            if (host.hasRetiredIntents) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .background(AkortColors.Warn, RoundedCornerShape(10.dp))
                        .padding(horizontal = 10.dp, vertical = 8.dp)
                        .testTag("settings.host.retired.${host.envId}"),
                    verticalArrangement = Arrangement.spacedBy(2.dp)
                ) {
                    Text(
                        text = if (host.retiredIntentsUnreadable) {
                            stringResource(R.string.inbox_retired_unreadable, host.envId)
                        } else {
                            stringResource(R.string.settings_host_retired_intents, host.retiredIntentCount.toInt())
                        },
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Reconnect
                    )
                    Text(
                        text = stringResource(R.string.settings_host_retired_mobile_note),
                        style = MaterialTheme.typography.labelSmall,
                        color = AkortColors.Muted
                    )
                    RetiredIntentsDiscardControl(
                        envId = host.envId,
                        buttonTag = "settings.host.retired_discard.${host.envId}",
                        onFetchRetiredIntents = onFetchRetiredIntents,
                        onDiscardRetiredIntents = onDiscardRetiredIntents
                    )
                }
            }

            // 3-Mode Connect matrix (Local/LAN, Relay, Tunnel/Public)
            Column(
                modifier = Modifier
                    .fillMaxWidth()
                    .background(AkortColors.Raised, RoundedCornerShape(12.dp))
                    .padding(10.dp),
                verticalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                // Mode 1: Direct / Local / LAN
                HostModeRow(
                    modeLabel = stringResource(R.string.settings_mode_direct),
                    detail = host.modes.directEndpoint?.let { stringResource(R.string.settings_mode_configured, it) }
                        ?: stringResource(R.string.settings_mode_unconfigured),
                    action = null
                )

                // Mode 2: Relay / Coordination
                HostModeRow(
                    modeLabel = stringResource(R.string.settings_mode_coordination),
                    detail = host.modes.coordinationUrl?.let { stringResource(R.string.settings_mode_configured, it) }
                        ?: stringResource(R.string.settings_mode_unconfigured),
                    action = {
                        if (host.modes.coordinationUrl != null) {
                            TextButton(
                                onClick = { onDisableRelay(host.envId) },
                                modifier = Modifier
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("settings.host.disable_relay.${host.envId}")
                            ) {
                                Text(stringResource(R.string.settings_mode_disable_relay), color = AkortColors.Danger)
                            }
                        } else {
                            TextButton(
                                onClick = { onRequestEnableRelay(host) },
                                modifier = Modifier
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("settings.host.enable_relay.${host.envId}")
                            ) {
                                Text(stringResource(R.string.settings_mode_enable_relay), color = AkortColors.Accent)
                            }
                        }
                    }
                )

                // Mode 3: Tunnel / Direct Public
                HostModeRow(
                    modeLabel = stringResource(R.string.settings_mode_direct_public),
                    detail = host.modes.publicEndpoint?.let { stringResource(R.string.settings_mode_configured, it) }
                        ?: stringResource(R.string.settings_mode_unconfigured),
                    action = {
                        if (host.modes.publicEndpoint != null) {
                            TextButton(
                                onClick = { onDisableTunnel(host.envId) },
                                modifier = Modifier
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("settings.host.disable_tunnel.${host.envId}")
                            ) {
                                Text(stringResource(R.string.settings_mode_disable_tunnel), color = AkortColors.Danger)
                            }
                        } else {
                            TextButton(
                                onClick = { onRequestEnableTunnel(host) },
                                modifier = Modifier
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("settings.host.enable_tunnel.${host.envId}")
                            ) {
                                Text(stringResource(R.string.settings_mode_enable_tunnel), color = AkortColors.Accent)
                            }
                        }
                    }
                )

                if (host.modes.publicAllowedCidrs.isNotEmpty()) {
                    Text(
                        text = stringResource(R.string.settings_mode_tunnel_cidrs, host.modes.publicAllowedCidrs.joinToString(", ")),
                        style = MaterialTheme.typography.labelSmall,
                        color = AkortColors.Muted
                    )
                }
                if (host.modes.publicAllowsAnyAddress) {
                    Text(
                        text = stringResource(R.string.settings_mode_tunnel_any_warning),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Danger
                    )
                }
            }

            // Route priority order
            if (host.modes.order.isNotEmpty()) {
                Text(
                    text = stringResource(R.string.settings_route_order_title),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
                host.modes.order.forEachIndexed { idx, mode ->
                    Row(
                        modifier = Modifier
                            .fillMaxWidth()
                            .background(AkortColors.Raised, RoundedCornerShape(10.dp))
                            .padding(horizontal = 10.dp, vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically
                    ) {
                        Text(
                            text = stringResource(R.string.settings_route_order_item, idx + 1, routeModeLabel(mode)),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Ink,
                            modifier = Modifier.weight(1f)
                        )
                        IconButton(
                            enabled = idx > 0,
                            modifier = Modifier.testTag("settings.host.route_up.${host.envId}.${mode.name}"),
                            onClick = {
                                val next = host.modes.order.toMutableList()
                                val moved = next.removeAt(idx)
                                next.add(idx - 1, moved)
                                onSetRouteOrder(host.envId, next)
                            }
                        ) {
                            Icon(
                                imageVector = Icons.Outlined.ArrowUpward,
                                contentDescription = stringResource(R.string.settings_route_move_up),
                                tint = if (idx > 0) AkortColors.Ink else AkortColors.Disabled
                            )
                        }
                        IconButton(
                            enabled = idx + 1 < host.modes.order.size,
                            modifier = Modifier.testTag("settings.host.route_down.${host.envId}.${mode.name}"),
                            onClick = {
                                val next = host.modes.order.toMutableList()
                                val moved = next.removeAt(idx)
                                next.add(idx + 1, moved)
                                onSetRouteOrder(host.envId, next)
                            }
                        ) {
                            Icon(
                                imageVector = Icons.Outlined.ArrowDownward,
                                contentDescription = stringResource(R.string.settings_route_move_down),
                                tint = if (idx + 1 < host.modes.order.size) AkortColors.Ink else AkortColors.Disabled
                            )
                        }
                    }
                }
            }

            if (host.modes.hops.isNotEmpty()) {
                Text(
                    text = stringResource(R.string.settings_route_hops_title),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
                host.modes.hops.forEach { hop ->
                    Text(
                        text = stringResource(R.string.settings_route_hop_item, routeKindLabel(hop.kind), hop.endpoint),
                        style = MaterialTheme.typography.labelSmall,
                        color = AkortColors.Tertiary
                    )
                }
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                Button(
                    onClick = { onConnect(host.envId) },
                    modifier = Modifier
                        .weight(1f)
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("settings.host.connect.${host.envId}"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = if (isCurrent) AkortColors.Tint else AkortColors.Tray,
                        contentColor = AkortColors.Ink
                    ),
                    shape = RoundedCornerShape(10.dp)
                ) {
                    Text(stringResource(if (isCurrent) R.string.settings_host_connected else R.string.settings_host_connect))
                }
                Button(
                    onClick = { onRequestForget(host) },
                    modifier = Modifier
                        .weight(1f)
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("settings.host.forget.${host.envId}"),
                    colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Danger),
                    shape = RoundedCornerShape(10.dp)
                ) {
                    Text(stringResource(R.string.settings_host_forget))
                }
            }
        }
    }
}

@Composable
private fun HostModeRow(
    modeLabel: String,
    detail: String,
    action: (@Composable () -> Unit)?
) {
    Row(
        modifier = Modifier.fillMaxWidth(),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween
    ) {
        Column(modifier = Modifier.weight(1f)) {
            Text(text = modeLabel, style = MaterialTheme.typography.titleMedium, color = AkortColors.Ink)
            Text(text = detail, style = MaterialTheme.typography.labelSmall, color = AkortColors.Muted)
        }
        action?.invoke()
    }
}

@Composable
internal fun SettingsStatusPill(
    text: String,
    color: Color,
    background: Color,
    modifier: Modifier = Modifier
) {
    Text(
        text = text,
        style = MaterialTheme.typography.labelSmall,
        color = color,
        modifier = modifier
            .background(background, RoundedCornerShape(6.dp))
            .padding(horizontal = 8.dp, vertical = 3.dp)
    )
}

@Composable
fun PairMachineDialog(
    onDismiss: () -> Unit,
    onBeginQr: (String, String) -> Unit,
    onBeginTyped: (String, String) -> Unit
) {
    var mode by rememberSaveable { mutableStateOf(PairingInputMode.Qr) }
    var qrText by rememberSaveable { mutableStateOf("") }
    var address by rememberSaveable { mutableStateOf("") }
    var pairingCode by rememberSaveable { mutableStateOf("") }

    val canSubmit = when (mode) {
        PairingInputMode.Qr -> qrText.isNotBlank() && address.isNotBlank()
        PairingInputMode.Typed -> address.isNotBlank() && pairingCode.isNotBlank()
    }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = AkortColors.Palette,
        title = { Text(stringResource(R.string.settings_pair_manual_title), color = AkortColors.Ink) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                Text(
                    text = stringResource(R.string.settings_pair_manual_hint),
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Muted
                )
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    FilterChip(
                        selected = mode == PairingInputMode.Qr,
                        onClick = { mode = PairingInputMode.Qr },
                        modifier = Modifier
                            .heightIn(min = AkortDimens.FilterChipHeight)
                            .testTag("settings.pair.mode.qr"),
                        label = { Text(stringResource(R.string.settings_pair_mode_qr)) },
                        colors = FilterChipDefaults.filterChipColors(
                            selectedContainerColor = AkortColors.Tint,
                            selectedLabelColor = AkortColors.Ink,
                            containerColor = AkortColors.Panel,
                            labelColor = AkortColors.Muted
                        )
                    )
                    FilterChip(
                        selected = mode == PairingInputMode.Typed,
                        onClick = { mode = PairingInputMode.Typed },
                        modifier = Modifier
                            .heightIn(min = AkortDimens.FilterChipHeight)
                            .testTag("settings.pair.mode.typed"),
                        label = { Text(stringResource(R.string.settings_pair_mode_typed)) },
                        colors = FilterChipDefaults.filterChipColors(
                            selectedContainerColor = AkortColors.Tint,
                            selectedLabelColor = AkortColors.Ink,
                            containerColor = AkortColors.Panel,
                            labelColor = AkortColors.Muted
                        )
                    )
                }

                if (mode == PairingInputMode.Qr) {
                    OutlinedTextField(
                        value = qrText,
                        onValueChange = { qrText = it },
                        singleLine = true,
                        modifier = Modifier
                            .fillMaxWidth()
                            .testTag("settings.pair.qr_input"),
                        label = { Text(stringResource(R.string.settings_pair_qr_label)) },
                        placeholder = { Text(stringResource(R.string.settings_pair_qr_placeholder), color = AkortColors.Muted) },
                        colors = settingsFieldColors()
                    )
                }

                OutlinedTextField(
                    value = address,
                    onValueChange = { address = it },
                    singleLine = true,
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("settings.pair.address_input"),
                    label = { Text(stringResource(R.string.settings_pair_address_label)) },
                    placeholder = { Text(stringResource(R.string.settings_pair_address_placeholder), color = AkortColors.Muted) },
                    colors = settingsFieldColors()
                )

                if (mode == PairingInputMode.Typed) {
                    OutlinedTextField(
                        value = pairingCode,
                        onValueChange = { pairingCode = it },
                        singleLine = true,
                        modifier = Modifier
                            .fillMaxWidth()
                            .testTag("settings.pair.code_input"),
                        label = { Text(stringResource(R.string.settings_pair_code_label)) },
                        placeholder = { Text(stringResource(R.string.settings_pair_code_placeholder), color = AkortColors.Muted) },
                        colors = settingsFieldColors()
                    )
                }
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
            }
        },
        confirmButton = {
            Button(
                enabled = canSubmit,
                onClick = {
                    when (mode) {
                        PairingInputMode.Qr -> onBeginQr(qrText.trim(), address.trim())
                        PairingInputMode.Typed -> onBeginTyped(address.trim(), pairingCode.trim())
                    }
                    onDismiss()
                },
                modifier = Modifier.testTag("settings.pair.submit"),
                colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary)
            ) {
                Text(stringResource(R.string.settings_pair_begin))
            }
        }
    )
}

@Composable
fun EnableRelayDialog(
    host: PairedHostRecord,
    onDismiss: () -> Unit,
    onConfirm: (String, String) -> Unit
) {
    var relayUrl by rememberSaveable(host.envId) { mutableStateOf(host.modes.coordinationUrl.orEmpty()) }
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = AkortColors.Palette,
        title = { Text(stringResource(R.string.settings_relay_dialog_title), color = AkortColors.Ink) },
        text = {
            OutlinedTextField(
                value = relayUrl,
                onValueChange = { relayUrl = it },
                singleLine = true,
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("settings.relay.url_input"),
                label = { Text(stringResource(R.string.settings_relay_url_label)) },
                placeholder = { Text(stringResource(R.string.settings_relay_url_placeholder), color = AkortColors.Muted) },
                colors = settingsFieldColors()
            )
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
            }
        },
        confirmButton = {
            Button(
                enabled = relayUrl.isNotBlank(),
                onClick = {
                    onConfirm(host.envId, relayUrl.trim())
                    onDismiss()
                },
                modifier = Modifier.testTag("settings.relay.confirm"),
                colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary)
            ) {
                Text(stringResource(R.string.common_save))
            }
        }
    )
}

@Composable
fun EnableTunnelDialog(
    host: PairedHostRecord,
    onDismiss: () -> Unit,
    onConfirm: (String, String, List<String>, Boolean) -> Unit
) {
    var endpoint by rememberSaveable(host.envId) { mutableStateOf(host.modes.publicEndpoint.orEmpty()) }
    var cidrsText by rememberSaveable(host.envId) { mutableStateOf(host.modes.publicAllowedCidrs.joinToString(", ")) }
    var riskAcknowledged by rememberSaveable(host.envId) { mutableStateOf(false) }
    val parsedCidrs = cidrsText.split(",").map { it.trim() }.filter { it.isNotEmpty() }
    val allowsAnyCidr = parsedCidrs.any { it == "0.0.0.0/0" || it == "::/0" }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = AkortColors.Palette,
        title = { Text(stringResource(R.string.settings_tunnel_dialog_title), color = AkortColors.Ink) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                OutlinedTextField(
                    value = endpoint,
                    onValueChange = { endpoint = it },
                    singleLine = true,
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("settings.tunnel.endpoint_input"),
                    label = { Text(stringResource(R.string.settings_tunnel_endpoint_label)) },
                    placeholder = { Text(stringResource(R.string.settings_tunnel_endpoint_placeholder), color = AkortColors.Muted) },
                    colors = settingsFieldColors()
                )
                OutlinedTextField(
                    value = cidrsText,
                    onValueChange = { cidrsText = it },
                    singleLine = true,
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("settings.tunnel.cidrs_input"),
                    label = { Text(stringResource(R.string.settings_tunnel_cidrs_label)) },
                    placeholder = { Text(stringResource(R.string.settings_tunnel_cidrs_placeholder), color = AkortColors.Muted) },
                    colors = settingsFieldColors()
                )
                if (allowsAnyCidr) {
                    Text(
                        text = stringResource(R.string.settings_mode_tunnel_any_warning),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Danger,
                        modifier = Modifier.testTag("settings.tunnel.any_cidr_warning")
                    )
                }
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .heightIn(min = AkortDimens.MinTarget)
                        .clickable { riskAcknowledged = !riskAcknowledged },
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    Checkbox(
                        checked = riskAcknowledged,
                        onCheckedChange = { riskAcknowledged = it },
                        modifier = Modifier.testTag("settings.tunnel.risk_checkbox"),
                        colors = CheckboxDefaults.colors(
                            checkedColor = AkortColors.Danger,
                            uncheckedColor = AkortColors.Muted,
                            checkmarkColor = AkortColors.Bg
                        )
                    )
                    Text(
                        text = stringResource(R.string.settings_tunnel_risk_ack),
                        style = MaterialTheme.typography.bodyMedium,
                        color = AkortColors.Body
                    )
                }
            }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
            }
        },
        confirmButton = {
            Button(
                enabled = endpoint.isNotBlank() && parsedCidrs.isNotEmpty() && riskAcknowledged,
                onClick = {
                    onConfirm(host.envId, endpoint.trim(), parsedCidrs, riskAcknowledged)
                    onDismiss()
                },
                modifier = Modifier.testTag("settings.tunnel.confirm"),
                colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary)
            ) {
                Text(stringResource(R.string.common_save))
            }
        }
    )
}

@Composable
fun ForgetHostDialog(
    envId: String,
    displayName: String,
    onDismiss: () -> Unit,
    onConfirm: (String) -> Unit
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = AkortColors.Palette,
        title = { Text(stringResource(R.string.settings_host_forget_title), color = AkortColors.Ink) },
        text = {
            Text(
                text = stringResource(R.string.settings_host_forget_message, displayName),
                style = MaterialTheme.typography.bodyMedium,
                color = AkortColors.Body
            )
        },
        dismissButton = {
            TextButton(onClick = onDismiss) {
                Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
            }
        },
        confirmButton = {
            Button(
                onClick = {
                    onConfirm(envId)
                    onDismiss()
                },
                modifier = Modifier.testTag("settings.host.forget_confirm"),
                colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Danger, contentColor = AkortColors.Bg)
            ) {
                Text(stringResource(R.string.settings_host_forget_confirm))
            }
        }
    )
}

@Composable
internal fun settingsFieldColors() = OutlinedTextFieldDefaults.colors(
    focusedContainerColor = AkortColors.Composer,
    unfocusedContainerColor = AkortColors.Composer,
    focusedBorderColor = AkortColors.Focus,
    unfocusedBorderColor = AkortColors.InputEdge,
    focusedTextColor = AkortColors.Ink,
    unfocusedTextColor = AkortColors.Ink
)
