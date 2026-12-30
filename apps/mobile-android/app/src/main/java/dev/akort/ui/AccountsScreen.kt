package dev.akort.ui

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.ArrowDownward
import androidx.compose.material.icons.outlined.ArrowUpward
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.RadioButton
import androidx.compose.material3.RadioButtonDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.AccountDrainPolicy
import dev.akort.bridge.AccountLifecycleStatus
import dev.akort.bridge.AccountRecord
import dev.akort.bridge.AccountSourceRecord
import dev.akort.bridge.AkortUiState
import dev.akort.bridge.DraftKeys
import dev.akort.bridge.DraftSlot
import dev.akort.bridge.FailbackPolicy
import dev.akort.bridge.FallbackPolicy
import dev.akort.bridge.RouteExecutionMode
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens
import dev.akort.ui.inbox.AccountRecordCard
import dev.akort.ui.inbox.AccountSourceCard
import dev.akort.ui.inbox.AccountSourceEditorDialog
import dev.akort.ui.inbox.AccountSourceText
import dev.akort.ui.inbox.AccountsActions
import dev.akort.ui.inbox.AccountsErrorBanner
import dev.akort.ui.inbox.ForceMigrateConfirmDialog
import dev.akort.ui.inbox.RemoveAccountSourceDialog

@Composable
fun AccountsScreen(
    state: AkortUiState,
    onBack: () -> Unit,
    onUpdateAccountStatus: (String, String, AccountLifecycleStatus, AccountDrainPolicy) -> Unit,
    onSaveFallbackPolicy: (FallbackPolicy) -> Unit,
    actions: AccountsActions = AccountsActions()
) {
    var searchQuery by rememberSaveable { mutableStateOf("") }
    val hostId = state.composerEnvironmentId
    var stagedPolicy by remember(hostId, state.fallbackPolicy) { mutableStateOf(state.fallbackPolicy) }
    val outageSecs = state.drafts.stored(DraftSlot(hostId, DraftKeys.FALLBACK_OUTAGE_SECS))
    var forceMigrateTarget by remember(hostId) { mutableStateOf<AccountRecord?>(null) }
    var showSourceEditor by remember(hostId) { mutableStateOf(false) }
    var editSourceTarget by remember(hostId) { mutableStateOf<AccountSourceRecord?>(null) }
    var removeSourceTarget by remember(hostId) { mutableStateOf<AccountSourceRecord?>(null) }
    val sourceTexts = { source: AccountSourceRecord? ->
        AccountSourceText.entries.associateWith { state.composerDraft(DraftKeys.accountSource(source?.id, it.field)) }
    }

    val accountsById = state.accounts.associateBy { it.id }
    val linkedAccountIds = state.accountSources.mapNotNull { it.accountId }.toSet()
    val query = searchQuery.trim()

    val sourcesByHarness = state.accountSources
        .filter { source ->
            query.isEmpty() ||
                source.label.contains(query, ignoreCase = true) ||
                source.harnessKey.contains(query, ignoreCase = true) ||
                source.upstreamIdentity.contains(query, ignoreCase = true) ||
                source.kind.name.contains(query, ignoreCase = true)
        }
        .groupBy { it.harnessKey }
        .toSortedMap()

    val standaloneAccounts = state.accounts.filter { account ->
        account.id !in linkedAccountIds && (
            query.isEmpty() ||
                account.harnessName.contains(query, ignoreCase = true) ||
                account.label.contains(query, ignoreCase = true) ||
                account.harnessId.contains(query, ignoreCase = true)
            )
    }

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(AkortColors.Bg)
            .padding(horizontal = AkortDimens.SideGutter)
            .testTag("accounts.list"),
        verticalArrangement = Arrangement.spacedBy(12.dp)
    ) {
        item(key = "accounts-top-bar") {
            Row(
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = AkortDimens.TopAppContentHeight),
                verticalAlignment = Alignment.CenterVertically
            ) {
                IconButton(onClick = onBack) {
                    Icon(
                        imageVector = Icons.AutoMirrored.Outlined.ArrowBack,
                        contentDescription = stringResource(R.string.accounts_back),
                        tint = AkortColors.Ink
                    )
                }
                Text(
                    text = stringResource(R.string.accounts_title),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink,
                    maxLines = 1,
                    modifier = Modifier.weight(1f)
                )
                IconButton(
                    onClick = { actions.onRefreshSources() },
                    modifier = Modifier.testTag("accounts.refresh")
                ) {
                    Icon(
                        imageVector = Icons.Outlined.Refresh,
                        contentDescription = stringResource(R.string.accounts_refresh),
                        tint = AkortColors.Ink
                    )
                }
                Button(
                    onClick = {
                        editSourceTarget = null
                        showSourceEditor = true
                    },
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("accounts.add_source.button"),
                    contentPadding = PaddingValues(horizontal = 10.dp, vertical = 0.dp),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Primary,
                        contentColor = AkortColors.OnPrimary
                    ),
                    shape = RoundedCornerShape(10.dp)
                ) {
                    Icon(Icons.Outlined.Add, contentDescription = null)
                    Text(
                        text = stringResource(R.string.accounts_add_source),
                        modifier = Modifier.padding(start = 4.dp)
                    )
                }
            }
        }

        state.lastBridgeError?.let { error ->
            item(key = "accounts-error") {
                AccountsErrorBanner(message = error)
            }
        }

        item(key = "accounts-search") {
            OutlinedTextField(
                value = searchQuery,
                onValueChange = { searchQuery = it },
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("accounts.search_input"),
                singleLine = true,
                shape = RoundedCornerShape(AkortDimens.SearchRadius),
                leadingIcon = { Icon(Icons.Outlined.Search, contentDescription = null, tint = AkortColors.Muted) },
                placeholder = { Text(stringResource(R.string.accounts_search), color = AkortColors.Muted) },
                colors = OutlinedTextFieldDefaults.colors(
                    focusedContainerColor = AkortColors.Panel,
                    unfocusedContainerColor = AkortColors.Panel,
                    focusedBorderColor = AkortColors.Focus,
                    unfocusedBorderColor = AkortColors.Line,
                    focusedTextColor = AkortColors.Ink,
                    unfocusedTextColor = AkortColors.Ink
                )
            )
        }

        item(key = "accounts-pools-title") {
            Text(
                text = stringResource(R.string.accounts_pools_title),
                style = MaterialTheme.typography.titleMedium,
                color = AkortColors.Ink
            )
        }

        sourcesByHarness.forEach { (harnessKey, groupSources) ->
            item(key = "source-harness-$harnessKey") {
                Text(
                    text = stringResource(R.string.accounts_harness_group, harnessKey),
                    style = MaterialTheme.typography.labelSmall,
                    color = AkortColors.Muted
                )
            }
            val orderedGroup = groupSources.sortedBy { it.priority }
            items(orderedGroup.size, key = { index -> "source-${orderedGroup[index].id}" }) { index ->
                val source = orderedGroup[index]
                val linkedAccount = source.accountId?.let { accountsById[it] }
                AccountSourceCard(
                    source = source,
                    linkedAccount = linkedAccount,
                    canMoveUp = orderedGroup.size > 1 && index > 0,
                    canMoveDown = orderedGroup.size > 1 && index + 1 < orderedGroup.size,
                    onToggleEnabled = { enabled -> actions.onSetSourceEnabled(source.id, enabled) },
                    onMoveUp = {
                        if (index > 0) {
                            val reordered = fullHarnessOrder(state.accountSources, source.harnessKey).toMutableList()
                            val pos = reordered.indexOf(source.id)
                            if (pos > 0) {
                                val moved = reordered.removeAt(pos)
                                reordered.add(pos - 1, moved)
                                actions.onReorderSources(source.harnessKey, reordered)
                            }
                        }
                    },
                    onMoveDown = {
                        if (index + 1 < orderedGroup.size) {
                            val reordered = fullHarnessOrder(state.accountSources, source.harnessKey).toMutableList()
                            val pos = reordered.indexOf(source.id)
                            if (pos >= 0 && pos + 1 < reordered.size) {
                                val moved = reordered.removeAt(pos)
                                reordered.add(pos + 1, moved)
                                actions.onReorderSources(source.harnessKey, reordered)
                            }
                        }
                    },
                    onEdit = {
                        val texts = sourceTexts(source)
                        if (texts.values.all { it.text.isBlank() }) {
                            texts.forEach { (text, draft) -> actions.onDraftChange(draft.token, text.initial(source).orEmpty()) }
                        }
                        editSourceTarget = source
                        showSourceEditor = true
                    },
                    onRequestRemove = { removeSourceTarget = source },
                    onUpdateAccountStatus = onUpdateAccountStatus,
                    onRequestForceMigrate = { forceMigrateTarget = it }
                )
            }
        }

        if (state.accountSources.isEmpty() && state.accounts.isEmpty()) {
            item(key = "accounts-empty") {
                Text(
                    text = stringResource(R.string.accounts_search_empty),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }
        } else if (query.isNotEmpty() && standaloneAccounts.isEmpty() && sourcesByHarness.isEmpty()) {
            item(key = "accounts-no-matches") {
                Text(
                    text = stringResource(R.string.accounts_search_empty),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }
        }

        if (standaloneAccounts.isNotEmpty()) {
            item(key = "accounts-standalone-title") {
                Text(
                    text = stringResource(R.string.accounts_standalone_title),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink
                )
            }
            items(standaloneAccounts.size, key = { "standalone-${standaloneAccounts[it].id}" }) { index ->
                val account = standaloneAccounts[index]
                AccountRecordCard(
                    account = account,
                    onUpdateAccountStatus = onUpdateAccountStatus,
                    onRequestForceMigrate = { forceMigrateTarget = it }
                )
            }
        }

        stagedPolicy?.let { policy ->
            item(key = "accounts-fallback-policy") {
                FallbackPolicyEditor(
                    policy = policy,
                    onUpdate = { stagedPolicy = it },
                    outageText = outageSecs?.text ?: policy.onProviderOutageAfterSecs?.toString().orEmpty(),
                    onOutageChange = {
                        actions.onDraftChange(state.composerDraft(DraftKeys.FALLBACK_OUTAGE_SECS).token, it)
                    },
                    onCancel = {
                        outageSecs?.let { actions.onDiscardDrafts(listOf(it.token)) }
                        stagedPolicy = state.fallbackPolicy
                    },
                    onSave = {
                        if (outageSecs == null) onSaveFallbackPolicy(policy) else actions.onSaveFallbackPolicy(policy, outageSecs.token)
                    }
                )
            }
        }

        item(key = "accounts-bottom-spacer") { Spacer(Modifier.height(16.dp)) }
    }

    if (showSourceEditor) {
        val texts = sourceTexts(editSourceTarget)
        AccountSourceEditorDialog(
            initial = editSourceTarget,
            texts = texts,
            onDraftChange = actions.onDraftChange,
            onDismiss = {
                actions.onDiscardDrafts(texts.values.map { it.token })
                showSourceEditor = false
                editSourceTarget = null
            },
            onSave = { fields, build ->
                actions.onSaveSource(fields, build)
                showSourceEditor = false
                editSourceTarget = null
            }
        )
    }

    removeSourceTarget?.let { target ->
        RemoveAccountSourceDialog(
            source = target,
            onDismiss = { removeSourceTarget = null },
            onConfirm = {
                actions.onRemoveSource(target.id)
                removeSourceTarget = null
            }
        )
    }

    forceMigrateTarget?.let { target ->
        ForceMigrateConfirmDialog(
            account = target,
            onDismiss = { forceMigrateTarget = null },
            onConfirm = {
                onUpdateAccountStatus(
                    target.harnessId,
                    target.id,
                    AccountLifecycleStatus.Disconnected,
                    AccountDrainPolicy.ForceMigratePins
                )
                forceMigrateTarget = null
            }
        )
    }
}

private fun fullHarnessOrder(sources: List<AccountSourceRecord>, harnessKey: String): List<String> =
    sources.filter { it.harnessKey == harnessKey }.sortedBy { it.priority }.map { it.id }

@Composable
private fun FallbackPolicyEditor(
    policy: FallbackPolicy,
    outageText: String,
    onOutageChange: (String) -> Unit,
    onUpdate: (FallbackPolicy) -> Unit,
    onCancel: () -> Unit,
    onSave: () -> Unit
) {
    Surface(
        modifier = Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, AkortColors.CardEdge)
    ) {
        Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.SpaceBetween
            ) {
                Text(
                    text = stringResource(R.string.accounts_fallback_chain),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink
                )
                Text(
                    text = stringResource(R.string.accounts_scope_revision, policy.scopeLabel, policy.revision),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }

            policy.entries.forEachIndexed { idx, entry ->
                Column(
                    modifier = Modifier
                        .fillMaxWidth()
                        .background(AkortColors.Raised, RoundedCornerShape(12.dp))
                        .padding(horizontal = 10.dp, vertical = 8.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp)
                ) {
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically
                    ) {
                        Column(modifier = Modifier.weight(1f)) {
                            Text(
                                text = stringResource(
                                    R.string.accounts_fallback_entry_position,
                                    idx + 1,
                                    entry.harnessDisplay,
                                    entry.model
                                ),
                                style = MaterialTheme.typography.titleMedium,
                                color = AkortColors.Ink
                            )
                            Text(
                                text = stringResource(
                                    R.string.accounts_fallback_entry_meta,
                                    entry.poolLabel,
                                    entry.effort
                                ),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Muted
                            )
                        }
                        IconButton(
                            enabled = idx > 0,
                            onClick = {
                                val next = policy.entries.toMutableList()
                                val moved = next.removeAt(idx)
                                next.add(idx - 1, moved)
                                onUpdate(policy.copy(entries = next))
                            }
                        ) {
                            Icon(
                                imageVector = Icons.Outlined.ArrowUpward,
                                contentDescription = stringResource(R.string.accounts_move_up),
                                tint = if (idx > 0) AkortColors.Ink else AkortColors.Disabled
                            )
                        }
                        IconButton(
                            enabled = idx + 1 < policy.entries.size,
                            onClick = {
                                val next = policy.entries.toMutableList()
                                val moved = next.removeAt(idx)
                                next.add(idx + 1, moved)
                                onUpdate(policy.copy(entries = next))
                            }
                        ) {
                            Icon(
                                imageVector = Icons.Outlined.ArrowDownward,
                                contentDescription = stringResource(R.string.accounts_move_down),
                                tint = if (idx + 1 < policy.entries.size) AkortColors.Ink else AkortColors.Disabled
                            )
                        }
                    }
                    Row(
                        modifier = Modifier.horizontalScroll(rememberScrollState()),
                        horizontalArrangement = Arrangement.spacedBy(8.dp)
                    ) {
                        Text(
                            text = if (entry.eligible) {
                                stringResource(R.string.accounts_fallback_eligible)
                            } else {
                                entry.skippedReason?.takeIf { it.isNotBlank() }?.let {
                                    stringResource(R.string.accounts_fallback_skipped, it)
                                } ?: stringResource(R.string.accounts_fallback_skipped_default)
                            },
                            style = MaterialTheme.typography.labelSmall,
                            color = if (entry.eligible) AkortColors.StateRunning else AkortColors.Reconnect
                        )
                        Text(
                            text = when (entry.executionMode) {
                                RouteExecutionMode.LocalExecution -> stringResource(R.string.accounts_execution_local)
                                RouteExecutionMode.RemoteInference -> stringResource(R.string.accounts_execution_remote)
                            },
                            style = MaterialTheme.typography.labelSmall,
                            color = AkortColors.Muted
                        )
                    }
                }
            }

            Text(
                text = stringResource(R.string.accounts_fallback_triggers),
                style = MaterialTheme.typography.titleMedium,
                color = AkortColors.Ink
            )

            FallbackTriggerSwitch(
                labelRes = R.string.accounts_fallback_trigger_macro_quota,
                checked = policy.onMacroQuota,
                tag = "fallback.trigger.macro_quota",
                onCheckedChange = { onUpdate(policy.copy(onMacroQuota = it)) }
            )
            FallbackTriggerSwitch(
                labelRes = R.string.accounts_fallback_trigger_model_error,
                checked = policy.onModelError,
                tag = "fallback.trigger.model_error",
                onCheckedChange = { onUpdate(policy.copy(onModelError = it)) }
            )
            FallbackTriggerSwitch(
                labelRes = R.string.accounts_fallback_trigger_offline_local,
                checked = policy.onOfflineUseLocal,
                tag = "fallback.trigger.offline_local",
                onCheckedChange = { onUpdate(policy.copy(onOfflineUseLocal = it)) }
            )

            OutlinedTextField(
                value = outageText,
                onValueChange = { value -> onOutageChange(value.filter { it.isDigit() }) },
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("fallback.trigger.outage_secs"),
                singleLine = true,
                label = { Text(stringResource(R.string.accounts_fallback_trigger_outage_secs)) },
                colors = OutlinedTextFieldDefaults.colors(
                    focusedContainerColor = AkortColors.Panel,
                    unfocusedContainerColor = AkortColors.Panel,
                    focusedBorderColor = AkortColors.Focus,
                    unfocusedBorderColor = AkortColors.Line,
                    focusedTextColor = AkortColors.Ink,
                    unfocusedTextColor = AkortColors.Ink
                )
            )

            Text(
                text = stringResource(R.string.accounts_failback_policy),
                style = MaterialTheme.typography.titleMedium,
                color = AkortColors.Ink
            )

            FailbackPolicy.entries.forEach { option ->
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .heightIn(min = AkortDimens.MinTarget)
                        .clickable { onUpdate(policy.copy(failbackPolicy = option)) }
                        .testTag("failback.option.${option.name}"),
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    RadioButton(
                        selected = policy.failbackPolicy == option,
                        onClick = { onUpdate(policy.copy(failbackPolicy = option)) },
                        colors = RadioButtonDefaults.colors(
                            selectedColor = AkortColors.Primary,
                            unselectedColor = AkortColors.Muted
                        )
                    )
                    Column {
                        Text(option.title, style = MaterialTheme.typography.titleMedium, color = AkortColors.Ink)
                        Text(option.subtitle, style = MaterialTheme.typography.labelMedium, color = AkortColors.Muted)
                    }
                }
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(10.dp)
            ) {
                Button(
                    onClick = onCancel,
                    modifier = Modifier
                        .weight(1f)
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("fallback.cancel.button"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Tray,
                        contentColor = AkortColors.Ink
                    ),
                    shape = RoundedCornerShape(12.dp)
                ) { Text(stringResource(R.string.common_cancel)) }

                Button(
                    onClick = onSave,
                    modifier = Modifier
                        .weight(1f)
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("fallback.save.button"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Primary,
                        contentColor = AkortColors.OnPrimary
                    ),
                    shape = RoundedCornerShape(12.dp)
                ) { Text(stringResource(R.string.common_save)) }
            }
        }
    }
}

@Composable
private fun FallbackTriggerSwitch(
    labelRes: Int,
    checked: Boolean,
    tag: String,
    onCheckedChange: (Boolean) -> Unit
) {
    Row(
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = AkortDimens.MinTarget),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.SpaceBetween
    ) {
        Text(
            text = stringResource(labelRes),
            style = MaterialTheme.typography.labelMedium,
            color = AkortColors.Body,
            modifier = Modifier.weight(1f)
        )
        Switch(
            checked = checked,
            onCheckedChange = onCheckedChange,
            modifier = Modifier.testTag(tag),
            colors = SwitchDefaults.colors(
                checkedThumbColor = AkortColors.OnPrimary,
                checkedTrackColor = AkortColors.Primary,
                uncheckedThumbColor = AkortColors.Muted,
                uncheckedTrackColor = AkortColors.Raised
            )
        )
    }
}
