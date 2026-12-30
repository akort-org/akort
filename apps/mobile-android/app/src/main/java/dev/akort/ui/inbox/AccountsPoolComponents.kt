package dev.akort.ui.inbox

import android.text.format.DateFormat as AndroidDateFormat
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.ArrowDownward
import androidx.compose.material.icons.outlined.ArrowUpward
import androidx.compose.material.icons.outlined.Delete
import androidx.compose.material.icons.outlined.Edit
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.AccountDrainPolicy
import dev.akort.bridge.AccountLifecycleStatus
import dev.akort.bridge.AccountRecord
import dev.akort.bridge.AccountRefreshOwner
import dev.akort.bridge.AccountSourceInput
import dev.akort.bridge.AccountSourceKind
import dev.akort.bridge.AccountSourceRecord
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.ComposerDraft
import dev.akort.bridge.DraftToken
import dev.akort.bridge.FallbackPolicy
import dev.akort.bridge.ModelApprovalPolicyRecord
import dev.akort.bridge.QuotaWindowRecord
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens
import java.util.Date

data class AccountsActions(
    val onRefreshSources: () -> Unit = {},
    val onDraftChange: (DraftToken, String) -> Unit = { _, _ -> },
    val onDiscardDrafts: (List<DraftToken>) -> Unit = {},
    val onSaveSource: (List<DraftToken>, (List<String>) -> AccountSourceInput) -> Unit = { _, _ -> },
    val onSaveFallbackPolicy: (FallbackPolicy, DraftToken) -> Unit = { _, _ -> },
    val onSetSourceEnabled: (String, Boolean) -> Unit = { _, _ -> },
    val onRemoveSource: (String) -> Unit = {},
    val onReorderSources: (String, List<String>) -> Unit = { _, _ -> },
    val onSaveModelApprovalPolicy: (ModelApprovalPolicyRecord) -> Unit = {}
) {
    companion object {
        fun from(viewModel: AkortMobileViewModel): AccountsActions = AccountsActions(
            onRefreshSources = viewModel::refreshAccountSources,
            onDraftChange = viewModel::updateDraft,
            onDiscardDrafts = viewModel::discardDrafts,
            onSaveSource = viewModel::saveAccountSource,
            onSaveFallbackPolicy = { policy, outageSecs -> viewModel.saveFallbackPolicy(policy, outageSecs) },
            onSetSourceEnabled = viewModel::setAccountSourceEnabled,
            onRemoveSource = viewModel::removeAccountSource,
            onReorderSources = { harnessKey, ids -> viewModel.reorderAccountSources(harnessKey, ids) },
            onSaveModelApprovalPolicy = viewModel::saveModelApprovalPolicy
        )
    }
}

@Composable
fun AccountsErrorBanner(message: String) {
    Column(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("accounts.error_banner")
    ) {
        InboxErrorBanner(message = message)
    }
}

@Composable
fun accountSourceKindLabel(kind: AccountSourceKind): String = when (kind) {
    AccountSourceKind.Local -> stringResource(R.string.accounts_source_kind_local)
    AccountSourceKind.CliProxy -> stringResource(R.string.accounts_source_kind_cli_proxy)
    AccountSourceKind.Custom -> stringResource(R.string.accounts_source_kind_custom)
}

@Composable
fun accountRefreshOwnerLabel(owner: AccountRefreshOwner): String = when (owner) {
    AccountRefreshOwner.LocalHarness -> stringResource(R.string.accounts_refresh_owner_local_harness)
    AccountRefreshOwner.CliProxy -> stringResource(R.string.accounts_refresh_owner_cli_proxy)
    AccountRefreshOwner.None -> stringResource(R.string.accounts_refresh_owner_none)
}

@Composable
fun accountStatusLabel(status: AccountLifecycleStatus): String = when (status) {
    AccountLifecycleStatus.Active -> stringResource(R.string.accounts_status_active)
    AccountLifecycleStatus.Cooldown -> stringResource(R.string.accounts_status_cooldown)
    AccountLifecycleStatus.Draining -> stringResource(R.string.accounts_status_draining)
    AccountLifecycleStatus.Disabled -> stringResource(R.string.accounts_status_disabled)
    AccountLifecycleStatus.Disconnected -> stringResource(R.string.accounts_status_disconnected)
}

private fun accountStatusColor(status: AccountLifecycleStatus): Color = when (status) {
    AccountLifecycleStatus.Active -> AkortColors.StateRunning
    AccountLifecycleStatus.Cooldown -> AkortColors.Reconnect
    AccountLifecycleStatus.Draining -> AkortColors.StateNeedsYou
    AccountLifecycleStatus.Disabled, AccountLifecycleStatus.Disconnected -> AkortColors.Muted
}

private fun quotaBarColor(fraction: Float): Color = when {
    fraction < 0.70f -> AkortColors.StateRunning
    fraction < 0.90f -> AkortColors.Reconnect
    else -> AkortColors.Danger
}

@Composable
private fun resetTimeLabel(resetsAtMs: Long?): String? {
    if (resetsAtMs == null) return null
    val context = LocalContext.current
    val time = remember(resetsAtMs) {
        AndroidDateFormat.getTimeFormat(context).format(Date(resetsAtMs))
    }
    return stringResource(R.string.accounts_quota_resets_at, time)
}

@Composable
private fun PoolPill(
    text: String,
    color: Color,
    modifier: Modifier = Modifier
) {
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(8.dp),
        color = AkortColors.Raised,
        border = BorderStroke(1.dp, AkortColors.CardEdge)
    ) {
        Text(
            text = text,
            style = MaterialTheme.typography.labelSmall,
            color = color,
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 3.dp)
        )
    }
}

@Composable
fun QuotaWindowBar(
    window: QuotaWindowRecord,
    slotLabel: String,
    resetHint: String?,
    modifier: Modifier = Modifier
) {
    val fraction = window.usedFraction.toFloat().coerceIn(0f, 1f)
    val usedPct = (window.usedFraction.coerceIn(0.0, 1.0) * 100).toInt()
    val remainingPct = 100 - usedPct
    Column(
        modifier = modifier.fillMaxWidth(),
        verticalArrangement = Arrangement.spacedBy(4.dp)
    ) {
        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically
        ) {
            Text(slotLabel, style = MaterialTheme.typography.labelSmall, color = AkortColors.Ink)
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    text = stringResource(R.string.accounts_quota_used, usedPct),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Body
                )
                Text(
                    text = stringResource(R.string.accounts_quota_remaining, remainingPct),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }
        }
        LinearProgressIndicator(
            progress = { fraction },
            modifier = Modifier
                .fillMaxWidth()
                .height(6.dp),
            color = quotaBarColor(fraction),
            trackColor = AkortColors.Raised
        )
        if (resetHint != null) {
            Text(resetHint, style = MaterialTheme.typography.labelSmall, color = AkortColors.Muted)
        }
    }
}

@Composable
fun AccountLifecycleControls(
    account: AccountRecord,
    onUpdateAccountStatus: (String, String, AccountLifecycleStatus, AccountDrainPolicy) -> Unit,
    onRequestForceMigrate: (AccountRecord) -> Unit
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .horizontalScroll(rememberScrollState()),
        horizontalArrangement = Arrangement.spacedBy(8.dp)
    ) {
        if (account.status == AccountLifecycleStatus.Active) {
            Button(
                onClick = {
                    onUpdateAccountStatus(
                        account.harnessId,
                        account.id,
                        AccountLifecycleStatus.Draining,
                        AccountDrainPolicy.KeepPins
                    )
                },
                modifier = Modifier
                    .heightIn(min = AkortDimens.MinTarget)
                    .testTag("account.drain.${account.id}"),
                colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                shape = RoundedCornerShape(10.dp)
            ) { Text(stringResource(R.string.accounts_drain)) }

            Button(
                onClick = {
                    onUpdateAccountStatus(
                        account.harnessId,
                        account.id,
                        AccountLifecycleStatus.Disconnected,
                        AccountDrainPolicy.KeepPins
                    )
                },
                modifier = Modifier
                    .heightIn(min = AkortDimens.MinTarget)
                    .testTag("account.disconnect.${account.id}"),
                colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Danger),
                shape = RoundedCornerShape(10.dp)
            ) { Text(stringResource(R.string.accounts_disconnect)) }

            if (account.activePins > 0) {
                Button(
                    onClick = { onRequestForceMigrate(account) },
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("account.force_migrate.${account.id}"),
                    colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Danger),
                    shape = RoundedCornerShape(10.dp)
                ) { Text(stringResource(R.string.accounts_force_migrate)) }
            }
        } else {
            Button(
                onClick = {
                    onUpdateAccountStatus(
                        account.harnessId,
                        account.id,
                        AccountLifecycleStatus.Active,
                        AccountDrainPolicy.KeepPins
                    )
                },
                modifier = Modifier
                    .heightIn(min = AkortDimens.MinTarget)
                    .testTag("account.reconnect.${account.id}"),
                colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                shape = RoundedCornerShape(10.dp)
            ) { Text(stringResource(R.string.accounts_reconnect)) }
        }
    }
}

@Composable
fun AccountSourceCard(
    source: AccountSourceRecord,
    linkedAccount: AccountRecord?,
    canMoveUp: Boolean,
    canMoveDown: Boolean,
    onToggleEnabled: (Boolean) -> Unit,
    onMoveUp: () -> Unit,
    onMoveDown: () -> Unit,
    onEdit: () -> Unit,
    onRequestRemove: () -> Unit,
    onUpdateAccountStatus: (String, String, AccountLifecycleStatus, AccountDrainPolicy) -> Unit,
    onRequestForceMigrate: (AccountRecord) -> Unit
) {
    val effectiveStatus = linkedAccount?.status ?: source.accountStatus
        ?: if (source.enabled) AccountLifecycleStatus.Active else AccountLifecycleStatus.Disabled
    val showCooldown = source.inCooldown == true || effectiveStatus == AccountLifecycleStatus.Cooldown
    val activePins = linkedAccount?.activePins?.toLong() ?: source.activePins
    val pinGeneration = linkedAccount?.pinGeneration ?: source.generation
    val dedicatedWindowIds = setOfNotNull(source.window5h?.id, source.window7d?.id)
    val extraWindows = source.quotas.filter { it.id !in dedicatedWindowIds }
    val reset5h = linkedAccount?.resetFiveHour?.takeIf { it.isNotBlank() } ?: resetTimeLabel(source.window5h?.resetsAtMs)
    val reset7d = linkedAccount?.resetWeekly?.takeIf { it.isNotBlank() } ?: resetTimeLabel(source.window7d?.resetsAtMs)

    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("account_source.card.${source.id}"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, AkortColors.CardEdge)
    ) {
        Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(source.label, style = MaterialTheme.typography.titleMedium, color = AkortColors.Ink)
                Text(source.harnessKey, style = MaterialTheme.typography.labelSmall, color = AkortColors.Muted)
            }

            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically
            ) {
                PoolPill(
                    text = accountSourceKindLabel(source.kind),
                    color = when (source.kind) {
                        AccountSourceKind.Local -> AkortColors.StateRunning
                        AccountSourceKind.CliProxy -> AkortColors.StateWaiting
                        AccountSourceKind.Custom -> AkortColors.Accent
                    }
                )
                PoolPill(
                    text = stringResource(
                        R.string.accounts_refresh_owner_label,
                        accountRefreshOwnerLabel(source.refreshOwner)
                    ),
                    color = AkortColors.Muted
                )
                PoolPill(
                    text = stringResource(R.string.accounts_priority_badge, source.priority + 1),
                    color = AkortColors.Muted
                )
                PoolPill(
                    text = accountStatusLabel(effectiveStatus),
                    color = accountStatusColor(effectiveStatus),
                    modifier = Modifier.testTag("account_source.status.${source.id}")
                )
                if (showCooldown) {
                    PoolPill(
                        text = stringResource(R.string.accounts_cooldown_pill),
                        color = AkortColors.Reconnect,
                        modifier = Modifier.testTag("account_source.cooldown.${source.id}")
                    )
                }
                PoolPill(
                    text = stringResource(R.string.accounts_pins_generation, activePins, pinGeneration),
                    color = AkortColors.Body,
                    modifier = Modifier.testTag("account_source.pins.${source.id}")
                )
            }

            if (source.upstreamIdentity.isNotBlank()) {
                Text(
                    text = stringResource(R.string.accounts_source_identity, source.upstreamIdentity),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Body
                )
            }
            source.baseUrl?.takeIf { it.isNotBlank() }?.let { url ->
                Text(
                    text = stringResource(R.string.accounts_source_endpoint, url),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }
            source.homePath?.takeIf { it.isNotBlank() }?.let { path ->
                Text(
                    text = stringResource(R.string.accounts_source_home, path),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }

            source.window5h?.let { window ->
                QuotaWindowBar(
                    window = window,
                    slotLabel = stringResource(R.string.accounts_quota_5h),
                    resetHint = reset5h,
                    modifier = Modifier.testTag("account_source.quota_5h.${source.id}")
                )
            }
            source.window7d?.let { window ->
                QuotaWindowBar(
                    window = window,
                    slotLabel = stringResource(R.string.accounts_quota_7d),
                    resetHint = reset7d,
                    modifier = Modifier.testTag("account_source.quota_7d.${source.id}")
                )
            }
            extraWindows.forEach { window ->
                QuotaWindowBar(
                    window = window,
                    slotLabel = window.windowKey,
                    resetHint = resetTimeLabel(window.resetsAtMs),
                    modifier = Modifier.testTag("account_source.quota_${window.windowKey}.${source.id}")
                )
            }
            if (source.window5h == null && source.window7d == null && extraWindows.isEmpty()) {
                Text(
                    text = stringResource(R.string.accounts_no_quota_telemetry),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }

            if (linkedAccount != null) {
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("account.card.${linkedAccount.id}"),
                    verticalArrangement = Arrangement.spacedBy(6.dp)
                ) {
                    Text(
                        text = stringResource(R.string.accounts_linked_account),
                        style = MaterialTheme.typography.labelSmall,
                        color = AkortColors.Muted
                    )
                    Text(
                        text = linkedAccount.headroomSummary,
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Body
                    )
                    linkedAccount.localSlotsSummary?.let { slots ->
                        Text(slots, style = MaterialTheme.typography.labelMedium, color = AkortColors.Accent)
                    }
                    linkedAccount.rolloverNote?.let { note ->
                        Text(note, style = MaterialTheme.typography.labelMedium, color = AkortColors.Reconnect)
                    }
                    AccountLifecycleControls(
                        account = linkedAccount,
                        onUpdateAccountStatus = onUpdateAccountStatus,
                        onRequestForceMigrate = onRequestForceMigrate
                    )
                }
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.SpaceBetween
            ) {
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(6.dp)
                ) {
                    Text(
                        text = stringResource(R.string.accounts_enabled),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                    Switch(
                        checked = source.enabled,
                        onCheckedChange = onToggleEnabled,
                        modifier = Modifier.testTag("account_source.enable.${source.id}"),
                        colors = SwitchDefaults.colors(
                            checkedThumbColor = AkortColors.OnPrimary,
                            checkedTrackColor = AkortColors.Primary,
                            uncheckedThumbColor = AkortColors.Muted,
                            uncheckedTrackColor = AkortColors.Raised
                        )
                    )
                }
                Row(horizontalArrangement = Arrangement.spacedBy(2.dp)) {
                    IconButton(
                        enabled = canMoveUp,
                        onClick = onMoveUp,
                        modifier = Modifier.testTag("account_source.move_up.${source.id}")
                    ) {
                        Icon(
                            imageVector = Icons.Outlined.ArrowUpward,
                            contentDescription = stringResource(R.string.accounts_move_up),
                            tint = if (canMoveUp) AkortColors.Ink else AkortColors.Disabled
                        )
                    }
                    IconButton(
                        enabled = canMoveDown,
                        onClick = onMoveDown,
                        modifier = Modifier.testTag("account_source.move_down.${source.id}")
                    ) {
                        Icon(
                            imageVector = Icons.Outlined.ArrowDownward,
                            contentDescription = stringResource(R.string.accounts_move_down),
                            tint = if (canMoveDown) AkortColors.Ink else AkortColors.Disabled
                        )
                    }
                    IconButton(
                        onClick = onEdit,
                        modifier = Modifier.testTag("account_source.edit.${source.id}")
                    ) {
                        Icon(
                            imageVector = Icons.Outlined.Edit,
                            contentDescription = stringResource(R.string.accounts_edit_source),
                            tint = AkortColors.Ink
                        )
                    }
                    IconButton(
                        onClick = onRequestRemove,
                        modifier = Modifier.testTag("account_source.remove.${source.id}")
                    ) {
                        Icon(
                            imageVector = Icons.Outlined.Delete,
                            contentDescription = stringResource(R.string.accounts_remove_source),
                            tint = AkortColors.Danger
                        )
                    }
                }
            }
        }
    }
}

@Composable
fun AccountRecordCard(
    account: AccountRecord,
    onUpdateAccountStatus: (String, String, AccountLifecycleStatus, AccountDrainPolicy) -> Unit,
    onRequestForceMigrate: (AccountRecord) -> Unit
) {
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("account.card.${account.id}"),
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
                    text = stringResource(R.string.accounts_account_title, account.harnessName, account.label),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink,
                    modifier = Modifier.weight(1f)
                )
                PoolPill(
                    text = accountStatusLabel(account.status),
                    color = accountStatusColor(account.status)
                )
            }
            Row(
                modifier = Modifier.horizontalScroll(rememberScrollState()),
                horizontalArrangement = Arrangement.spacedBy(6.dp),
                verticalAlignment = Alignment.CenterVertically
            ) {
                if (account.status == AccountLifecycleStatus.Cooldown) {
                    PoolPill(
                        text = stringResource(R.string.accounts_cooldown_pill),
                        color = AkortColors.Reconnect,
                        modifier = Modifier.testTag("account.cooldown.${account.id}")
                    )
                }
                PoolPill(
                    text = stringResource(R.string.accounts_pins_generation, account.activePins, account.pinGeneration),
                    color = AkortColors.Body,
                    modifier = Modifier.testTag("account.pins.${account.id}")
                )
            }
            Text(account.headroomSummary, style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
            Text(
                text = stringResource(
                    R.string.accounts_account_reset_summary,
                    account.resetFiveHour,
                    account.resetWeekly,
                    account.sampleAge
                ),
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Muted
            )
            account.localSlotsSummary?.let { slots ->
                Text(slots, style = MaterialTheme.typography.labelMedium, color = AkortColors.Accent)
            }
            account.rolloverNote?.let { note ->
                Text(note, style = MaterialTheme.typography.labelMedium, color = AkortColors.Reconnect)
            }
            AccountLifecycleControls(
                account = account,
                onUpdateAccountStatus = onUpdateAccountStatus,
                onRequestForceMigrate = onRequestForceMigrate
            )
        }
    }
}

@Composable
private fun AccountSourceField(
    value: String,
    onValueChange: (String) -> Unit,
    labelRes: Int,
    tag: String,
    enabled: Boolean = true
) {
    OutlinedTextField(
        value = value,
        onValueChange = onValueChange,
        modifier = Modifier
            .fillMaxWidth()
            .testTag(tag),
        enabled = enabled,
        singleLine = true,
        label = { Text(stringResource(labelRes)) },
        colors = OutlinedTextFieldDefaults.colors(
            focusedContainerColor = AkortColors.Panel,
            unfocusedContainerColor = AkortColors.Panel,
            disabledContainerColor = AkortColors.Raised,
            focusedBorderColor = AkortColors.Focus,
            unfocusedBorderColor = AkortColors.Line,
            focusedTextColor = AkortColors.Ink,
            unfocusedTextColor = AkortColors.Ink,
            disabledTextColor = AkortColors.Muted
        )
    )
}

/** The texts of the source editor, in the order the save reads them. */
enum class AccountSourceText(val field: String, val initial: (AccountSourceRecord) -> String?) {
    Label("label", { it.label }),
    HarnessKey("harness_key", { it.harnessKey }),
    UpstreamIdentity("upstream_identity", { it.upstreamIdentity }),
    BaseUrl("base_url", { it.baseUrl }),
    SecretRef("secret_ref", { it.secretRef }),
    HomePath("home_path", { it.homePath })
}

@Composable
fun AccountSourceEditorDialog(
    initial: AccountSourceRecord?,
    texts: Map<AccountSourceText, ComposerDraft>,
    onDraftChange: (DraftToken, String) -> Unit,
    onDismiss: () -> Unit,
    onSave: (List<DraftToken>, (List<String>) -> AccountSourceInput) -> Unit
) {
    val label = texts.getValue(AccountSourceText.Label)
    val harnessKey = texts.getValue(AccountSourceText.HarnessKey)
    val upstreamIdentity = texts.getValue(AccountSourceText.UpstreamIdentity)
    val baseUrl = texts.getValue(AccountSourceText.BaseUrl)
    val secretRef = texts.getValue(AccountSourceText.SecretRef)
    val homePath = texts.getValue(AccountSourceText.HomePath)
    var kind by remember(initial?.id) { mutableStateOf(initial?.kind ?: AccountSourceKind.Local) }
    var refreshOwner by remember(initial?.id) {
        mutableStateOf(initial?.refreshOwner ?: AccountRefreshOwner.LocalHarness)
    }
    var enabled by remember(initial?.id) { mutableStateOf(initial?.enabled ?: true) }

    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = AkortColors.Palette,
        title = {
            Text(
                text = stringResource(
                    if (initial == null) R.string.accounts_add_source_title else R.string.accounts_edit_source_title
                ),
                color = AkortColors.Ink
            )
        },
        text = {
            Column(
                modifier = Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                AccountSourceField(
                    value = label.text,
                    onValueChange = { onDraftChange(label.token, it) },
                    labelRes = R.string.accounts_field_label,
                    tag = "account_source.dialog.label"
                )
                AccountSourceField(
                    value = harnessKey.text,
                    onValueChange = { onDraftChange(harnessKey.token, it) },
                    labelRes = R.string.accounts_field_harness_key,
                    tag = "account_source.dialog.harness",
                    enabled = initial == null
                )
                Text(
                    text = stringResource(R.string.accounts_field_kind),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
                Row(
                    modifier = Modifier.horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    AccountSourceKind.entries.forEach { option ->
                        FilterChip(
                            selected = kind == option,
                            onClick = { kind = option },
                            modifier = Modifier.testTag("account_source.dialog.kind.${option.name}"),
                            label = { Text(accountSourceKindLabel(option)) },
                            colors = FilterChipDefaults.filterChipColors(
                                selectedContainerColor = AkortColors.Tint,
                                selectedLabelColor = AkortColors.Ink,
                                containerColor = AkortColors.Raised,
                                labelColor = AkortColors.Muted
                            )
                        )
                    }
                }
                Text(
                    text = stringResource(R.string.accounts_field_refresh_owner),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
                Row(
                    modifier = Modifier.horizontalScroll(rememberScrollState()),
                    horizontalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    AccountRefreshOwner.entries.forEach { option ->
                        FilterChip(
                            selected = refreshOwner == option,
                            onClick = { refreshOwner = option },
                            modifier = Modifier.testTag("account_source.dialog.refresh.${option.name}"),
                            label = { Text(accountRefreshOwnerLabel(option)) },
                            colors = FilterChipDefaults.filterChipColors(
                                selectedContainerColor = AkortColors.Tint,
                                selectedLabelColor = AkortColors.Ink,
                                containerColor = AkortColors.Raised,
                                labelColor = AkortColors.Muted
                            )
                        )
                    }
                }
                AccountSourceField(
                    value = upstreamIdentity.text,
                    onValueChange = { onDraftChange(upstreamIdentity.token, it) },
                    labelRes = R.string.accounts_field_upstream_identity,
                    tag = "account_source.dialog.identity"
                )
                AccountSourceField(
                    value = baseUrl.text,
                    onValueChange = { onDraftChange(baseUrl.token, it) },
                    labelRes = R.string.accounts_field_base_url,
                    tag = "account_source.dialog.base_url"
                )
                AccountSourceField(
                    value = secretRef.text,
                    onValueChange = { onDraftChange(secretRef.token, it) },
                    labelRes = R.string.accounts_field_secret_ref,
                    tag = "account_source.dialog.secret_ref"
                )
                AccountSourceField(
                    value = homePath.text,
                    onValueChange = { onDraftChange(homePath.token, it) },
                    labelRes = R.string.accounts_field_home_path,
                    tag = "account_source.dialog.home_path"
                )
                Row(
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(8.dp)
                ) {
                    Text(
                        text = stringResource(R.string.accounts_enabled),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                    Switch(
                        checked = enabled,
                        onCheckedChange = { enabled = it },
                        modifier = Modifier.testTag("account_source.dialog.enabled"),
                        colors = SwitchDefaults.colors(
                            checkedThumbColor = AkortColors.OnPrimary,
                            checkedTrackColor = AkortColors.Primary,
                            uncheckedThumbColor = AkortColors.Muted,
                            uncheckedTrackColor = AkortColors.Raised
                        )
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
                onClick = {
                    val chosenKind = kind
                    val chosenOwner = refreshOwner
                    val chosenEnabled = enabled
                    onSave(AccountSourceText.entries.map { texts.getValue(it).token }) { saved ->
                        fun text(field: AccountSourceText): String = saved[field.ordinal]
                        AccountSourceInput(
                            id = initial?.id,
                            revision = initial?.revision ?: 0L,
                            kind = chosenKind,
                            harnessKey = text(AccountSourceText.HarnessKey),
                            label = text(AccountSourceText.Label),
                            priority = initial?.priority ?: 0,
                            enabled = chosenEnabled,
                            baseUrl = text(AccountSourceText.BaseUrl).takeIf { it.isNotEmpty() },
                            secretRef = text(AccountSourceText.SecretRef).takeIf { it.isNotEmpty() },
                            upstreamIdentity = text(AccountSourceText.UpstreamIdentity),
                            refreshOwner = chosenOwner,
                            homePath = text(AccountSourceText.HomePath).takeIf { it.isNotEmpty() },
                            generation = initial?.generation ?: 0L
                        )
                    }
                },
                enabled = label.text.isNotBlank() && harnessKey.text.isNotBlank(),
                modifier = Modifier.testTag("account_source.dialog.save"),
                colors = ButtonDefaults.buttonColors(
                    containerColor = AkortColors.Primary,
                    contentColor = AkortColors.OnPrimary
                )
            ) { Text(stringResource(R.string.common_save)) }
        }
    )
}

@Composable
fun RemoveAccountSourceDialog(
    source: AccountSourceRecord,
    onDismiss: () -> Unit,
    onConfirm: () -> Unit
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = AkortColors.Palette,
        title = {
            Text(stringResource(R.string.accounts_remove_source_dialog_title), color = AkortColors.Ink)
        },
        text = {
            Text(
                text = stringResource(
                    R.string.accounts_remove_source_dialog_message,
                    source.label,
                    source.harnessKey
                ),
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
                onClick = onConfirm,
                modifier = Modifier.testTag("account_source.remove_confirm"),
                colors = ButtonDefaults.buttonColors(
                    containerColor = AkortColors.Danger,
                    contentColor = AkortColors.Bg
                )
            ) { Text(stringResource(R.string.accounts_remove_source_confirm)) }
        }
    )
}

@Composable
fun ForceMigrateConfirmDialog(
    account: AccountRecord,
    onDismiss: () -> Unit,
    onConfirm: () -> Unit
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        containerColor = AkortColors.Palette,
        title = {
            Text(stringResource(R.string.accounts_force_migrate_title), color = AkortColors.Ink)
        },
        text = {
            Text(
                text = stringResource(
                    R.string.accounts_force_migrate_message,
                    account.harnessName,
                    account.label,
                    account.activePins
                ),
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
                onClick = onConfirm,
                modifier = Modifier.testTag("account.force_migrate_confirm"),
                colors = ButtonDefaults.buttonColors(
                    containerColor = AkortColors.Danger,
                    contentColor = AkortColors.Bg
                )
            ) { Text(stringResource(R.string.accounts_force_migrate_confirm)) }
        }
    )
}
