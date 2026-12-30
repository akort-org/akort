package dev.akort.ui.inbox

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.AkortUiState
import dev.akort.bridge.PairedHostRecord
import dev.akort.bridge.PendingOutboxItem
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens

@Composable
fun OutboxPanel(
    state: AkortUiState,
    actions: InboxActions
) {
    var editingItem by remember(state.composerEnvironmentId) { mutableStateOf<PendingOutboxItem?>(null) }
    var cancellingItem by remember(state.composerEnvironmentId) { mutableStateOf<PendingOutboxItem?>(null) }
    val retiredHosts = state.pairedHosts.filter { it.hasRetiredIntents }

    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("inbox.outbox.panel"),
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
                    text = stringResource(R.string.inbox_outbox_title),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink
                )
                Text(
                    text = stringResource(R.string.inbox_outbox_count, state.pendingOutbox.size),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically
            ) {
                Surface(
                    shape = RoundedCornerShape(8.dp),
                    color = AkortColors.Tint,
                    border = BorderStroke(1.dp, AkortColors.Primary)
                ) {
                    Text(
                        text = stringResource(R.string.inbox_outbox_badge_host_bound),
                        style = MaterialTheme.typography.labelSmall,
                        color = AkortColors.Ink,
                        modifier = Modifier.padding(horizontal = 8.dp, vertical = 3.dp)
                    )
                }
                val queuedOffline = state.isEnvironmentDisconnected && state.pendingOutbox.isNotEmpty()
                val stateRes = when {
                    queuedOffline -> R.string.inbox_outbox_state_queued_offline
                    state.pendingOutbox.isNotEmpty() -> R.string.inbox_outbox_state_ready
                    else -> R.string.inbox_outbox_state_reconciled
                }
                Text(
                    text = stringResource(stateRes),
                    style = MaterialTheme.typography.labelMedium,
                    color = when {
                        queuedOffline -> AkortColors.StateNeedsYou
                        state.pendingOutbox.isNotEmpty() -> AkortColors.StateWaiting
                        else -> AkortColors.Muted
                    }
                )
            }

            Button(
                onClick = { actions.onFlushOutbox() },
                enabled = !state.isEnvironmentDisconnected && state.pendingOutbox.isNotEmpty(),
                modifier = Modifier
                    .fillMaxWidth()
                    .heightIn(min = AkortDimens.MinTarget)
                    .testTag("inbox.outbox.flush"),
                colors = ButtonDefaults.buttonColors(
                    containerColor = AkortColors.Tray,
                    contentColor = AkortColors.Ink,
                    disabledContainerColor = AkortColors.Raised,
                    disabledContentColor = AkortColors.Disabled
                ),
                shape = RoundedCornerShape(12.dp)
            ) {
                Text(stringResource(R.string.inbox_outbox_flush))
            }

            if (state.pendingOutbox.isEmpty()) {
                Text(
                    text = stringResource(R.string.inbox_outbox_empty),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            } else {
                state.pendingOutbox.forEach { item ->
                    Surface(
                        modifier = Modifier
                            .fillMaxWidth()
                            .testTag("inbox.outbox.item.${item.clientRequestId}"),
                        shape = RoundedCornerShape(12.dp),
                        color = AkortColors.Raised,
                        border = BorderStroke(1.dp, AkortColors.Hairline)
                    ) {
                        Column(modifier = Modifier.padding(10.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            SelectionContainer {
                                Text(item.body, style = MaterialTheme.typography.bodyMedium, color = AkortColors.Ink)
                            }
                            item.refusedCode?.let { RefusedOutboxNotice(it) }
                            item.sendError?.let { OutboxSendErrorNotice(it) }
                            Text(
                                text = stringResource(R.string.inbox_outbox_item_host, item.environmentId, item.deviceId),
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
                                        editingItem = item
                                    },
                                    enabled = item.refusedCode == null,
                                    modifier = Modifier
                                        .weight(1f)
                                        .heightIn(min = AkortDimens.MinTarget)
                                        .testTag("inbox.outbox.edit.${item.clientRequestId}"),
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = AkortColors.Tray,
                                        contentColor = AkortColors.Ink
                                    ),
                                    shape = RoundedCornerShape(10.dp)
                                ) { Text(stringResource(R.string.inbox_outbox_edit)) }

                                Button(
                                    onClick = { cancellingItem = item },
                                    modifier = Modifier
                                        .weight(1f)
                                        .heightIn(min = AkortDimens.MinTarget)
                                        .testTag("inbox.outbox.cancel.${item.clientRequestId}"),
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = AkortColors.Tray,
                                        contentColor = AkortColors.Danger
                                    ),
                                    shape = RoundedCornerShape(10.dp)
                                ) { Text(stringResource(R.string.inbox_outbox_cancel_entry)) }
                            }
                        }
                    }
                }
            }

            retiredHosts.forEach { host ->
                RetiredIntentsRow(host = host, actions = actions)
            }
        }
    }

    cancellingItem?.let { item ->
        AlertDialog(
            onDismissRequest = { cancellingItem = null },
            containerColor = AkortColors.Palette,
            title = {
                Text(
                    text = stringResource(R.string.inbox_outbox_cancel_dialog_title),
                    color = AkortColors.Ink
                )
            },
            text = {
                Text(
                    text = stringResource(R.string.inbox_outbox_cancel_dialog_message),
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Body
                )
            },
            dismissButton = {
                TextButton(onClick = { cancellingItem = null }) {
                    Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        actions.onCancelOutboxEntry(item.clientRequestId)
                        cancellingItem = null
                    },
                    modifier = Modifier.testTag("inbox.outbox.cancel_confirm"),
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

    editingItem?.let { item ->
        val editedBody = state.outboxEdit(item)
        val closeEditor = {
            actions.onDiscardDrafts(listOf(editedBody.token))
            editingItem = null
        }
        AlertDialog(
            onDismissRequest = closeEditor,
            containerColor = AkortColors.Palette,
            title = {
                Text(
                    text = stringResource(R.string.inbox_outbox_edit_dialog_title),
                    color = AkortColors.Ink
                )
            },
            text = {
                OutlinedTextField(
                    value = editedBody.text,
                    onValueChange = { actions.onDraftChange(editedBody.token, it) },
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("inbox.outbox.edit_input"),
                    shape = RoundedCornerShape(12.dp),
                    colors = OutlinedTextFieldDefaults.colors(
                        focusedContainerColor = AkortColors.Composer,
                        unfocusedContainerColor = AkortColors.Composer,
                        focusedBorderColor = AkortColors.Focus,
                        unfocusedBorderColor = AkortColors.InputEdge,
                        focusedTextColor = AkortColors.Ink,
                        unfocusedTextColor = AkortColors.Ink
                    )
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
                        editingItem = null
                    },
                    enabled = editedBody.text.isNotBlank(),
                    modifier = Modifier.testTag("inbox.outbox.edit_save"),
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
internal fun RefusedOutboxNotice(code: String) {
    Text(
        text = stringResource(R.string.inbox_outbox_refused, code),
        style = MaterialTheme.typography.labelMedium,
        color = AkortColors.Danger,
        modifier = Modifier.testTag("outbox.refused")
    )
}

@Composable
internal fun OutboxSendErrorNotice(error: String) {
    Text(
        text = stringResource(R.string.inbox_outbox_send_error, error),
        style = MaterialTheme.typography.labelMedium,
        color = AkortColors.Danger,
        modifier = Modifier.testTag("outbox.send_error")
    )
}

@Composable
private fun RetiredIntentsRow(
    host: PairedHostRecord,
    actions: InboxActions
) {
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("inbox.outbox.retired.${host.envId}"),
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
                    stringResource(R.string.inbox_outbox_retired, host.retiredIntentCount, host.envId)
                },
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Reconnect
            )
            Text(
                text = stringResource(R.string.inbox_outbox_retired_mobile_note),
                style = MaterialTheme.typography.labelSmall,
                color = AkortColors.Muted
            )
            RetiredIntentsDiscardControl(
                envId = host.envId,
                buttonTag = "inbox.outbox.retired_discard.${host.envId}",
                onFetchRetiredIntents = actions.onFetchRetiredIntents,
                onDiscardRetiredIntents = actions.onDiscardRetiredIntents
            )
        }
    }
}
