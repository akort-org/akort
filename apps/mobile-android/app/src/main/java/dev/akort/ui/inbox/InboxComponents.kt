package dev.akort.ui.inbox

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import dev.akort.R
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.ApprovalDecision
import dev.akort.bridge.BrowserTabAttachment
import dev.akort.bridge.DesignGateState
import dev.akort.bridge.ExternalOriginApproval
import dev.akort.bridge.DraftToken
import dev.akort.bridge.ModelApprovalBindingRecord
import dev.akort.bridge.ModelApprovalPolicyRecord
import dev.akort.bridge.NeedsYouKind
import dev.akort.bridge.PendingOutboxItem
import dev.akort.bridge.ThreadReadGranteeKind
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens

data class InboxActions(
    val onDraftChange: (DraftToken, String) -> Unit = { _, _ -> },
    val onDiscardDrafts: (List<DraftToken>) -> Unit = {},
    val onSubmitReply: (String, DraftToken) -> Unit = { _, _ -> },
    val onApproveModel: (String, ModelApprovalBindingRecord) -> Unit = { _, _ -> },
    val onDenyModel: (String) -> Unit = {},
    val onSaveModelApprovalPolicy: (ModelApprovalPolicyRecord) -> Unit = {},
    val onAnswerBrowserOrigin: (String, ApprovalDecision) -> Unit = { _, _ -> },
    val onRefreshTabBindings: () -> Unit = {},
    val onApproveDesign: (String, Long, Long, String) -> Unit = { _, _, _, _ -> },
    val onReviseDesign: (String, Long, Long, DraftToken) -> Unit = { _, _, _, _ -> },
    val onWaiveDesignGate: (String, Long, DraftToken) -> Unit = { _, _, _ -> },
    val onRefreshDesignGate: (String) -> Unit = {},
    val onAdoptAgent: (String, String) -> Unit = { _, _ -> },
    val onCreateThreadReadGrant: (String, String, ThreadReadGranteeKind) -> Unit = { _, _, _ -> },
    val onCreateTypedThreadReadGrant: (DraftToken, DraftToken, ThreadReadGranteeKind) -> Unit = { _, _, _ -> },
    val onRevokeThreadReadGrant: (String) -> Unit = {},
    val onRefreshThreadReadGrants: () -> Unit = {},
    val onEditOutboxEntry: (String, DraftToken) -> Unit = { _, _ -> },
    val onCancelOutboxEntry: (String) -> Unit = {},
    val onFlushOutbox: () -> Unit = {},
    val onFetchRetiredIntents: suspend (String) -> Result<List<PendingOutboxItem>> = { Result.success(emptyList()) },
    val onDiscardRetiredIntents: (String, List<String>) -> Unit = { _, _ -> }
) {
    companion object {
        fun from(viewModel: AkortMobileViewModel): InboxActions = InboxActions(
            onDraftChange = viewModel::updateDraft,
            onDiscardDrafts = viewModel::discardDrafts,
            onSubmitReply = viewModel::submitNeedsYouReply,
            onApproveModel = viewModel::approveModel,
            onDenyModel = viewModel::denyModel,
            onSaveModelApprovalPolicy = viewModel::saveModelApprovalPolicy,
            onAnswerBrowserOrigin = viewModel::answerBrowserOriginApproval,
            onRefreshTabBindings = viewModel::refreshTabBindings,
            onApproveDesign = viewModel::approveDesign,
            onReviseDesign = viewModel::reviseDesign,
            onWaiveDesignGate = viewModel::waiveDesignGate,
            onRefreshDesignGate = viewModel::refreshDesignGate,
            onAdoptAgent = viewModel::adoptAgent,
            onCreateThreadReadGrant = viewModel::createThreadReadGrant,
            onCreateTypedThreadReadGrant = viewModel::createTypedThreadReadGrant,
            onRevokeThreadReadGrant = viewModel::revokeThreadReadGrant,
            onRefreshThreadReadGrants = viewModel::refreshThreadReadGrants,
            onEditOutboxEntry = viewModel::editOutboxEntry,
            onCancelOutboxEntry = viewModel::cancelOutboxEntry,
            onFlushOutbox = viewModel::flushOutbox,
            onFetchRetiredIntents = viewModel::fetchRetiredIntents,
            onDiscardRetiredIntents = viewModel::discardRetiredIntents
        )
    }
}

@Composable
fun InboxKindPill(kind: NeedsYouKind, modifier: Modifier = Modifier) {
    val label = when (kind) {
        NeedsYouKind.ModelApproval -> stringResource(R.string.inbox_kind_model_approval)
        NeedsYouKind.BrowserOrigin -> stringResource(R.string.inbox_kind_browser_origin)
        NeedsYouKind.Decision -> stringResource(R.string.inbox_kind_decision)
        NeedsYouKind.Approval -> stringResource(R.string.inbox_kind_approval)
        NeedsYouKind.Escalation -> stringResource(R.string.inbox_kind_escalation)
        NeedsYouKind.Grant -> stringResource(R.string.inbox_kind_grant)
        NeedsYouKind.FailedCi -> stringResource(R.string.inbox_kind_failed_ci)
        NeedsYouKind.Other -> stringResource(R.string.inbox_kind_other)
        NeedsYouKind.ActionPrompt -> stringResource(R.string.inbox_kind_action_prompt)
    }
    val accent = when (kind) {
        NeedsYouKind.ModelApproval -> AkortColors.Accent
        NeedsYouKind.BrowserOrigin -> AkortColors.StateWaiting
        NeedsYouKind.FailedCi -> AkortColors.StateFailed
        NeedsYouKind.Grant -> AkortColors.StateRunning
        else -> AkortColors.Muted
    }
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(8.dp),
        color = AkortColors.Raised,
        border = BorderStroke(1.dp, AkortColors.CardEdge)
    ) {
        Text(
            text = label,
            style = MaterialTheme.typography.labelSmall,
            color = accent,
            modifier = Modifier.padding(horizontal = 8.dp, vertical = 3.dp)
        )
    }
}

@Composable
fun InboxErrorBanner(message: String) {
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("inbox.error_banner"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Warn,
        border = BorderStroke(1.dp, AkortColors.Danger)
    ) {
        Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(
                text = stringResource(R.string.inbox_error_banner_title),
                style = MaterialTheme.typography.titleMedium,
                color = AkortColors.Danger
            )
            Text(text = message, style = MaterialTheme.typography.bodyMedium, color = AkortColors.Body)
        }
    }
}

@Composable
fun InboxOfflineBanner() {
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("inbox.offline_banner"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Tray,
        border = BorderStroke(1.dp, AkortColors.Reconnect)
    ) {
        Text(
            text = stringResource(R.string.inbox_offline_banner),
            style = MaterialTheme.typography.bodyMedium,
            color = AkortColors.Reconnect,
            modifier = Modifier.padding(12.dp)
        )
    }
}

@Composable
fun InboxSectionHeader(title: String) {
    Text(text = title, style = MaterialTheme.typography.titleMedium, color = AkortColors.Ink)
}

@Composable
internal fun RetiredIntentsDiscardControl(
    envId: String,
    buttonTag: String,
    onFetchRetiredIntents: suspend (String) -> Result<List<PendingOutboxItem>>,
    onDiscardRetiredIntents: (String, List<String>) -> Unit
) {
    val scope = rememberCoroutineScope()
    var fetched by remember { mutableStateOf<List<PendingOutboxItem>?>(null) }
    var fetchError by remember { mutableStateOf<String?>(null) }
    var isLoading by remember { mutableStateOf(false) }

    fun loadRetiredIntents() {
        isLoading = true
        fetchError = null
        fetched = null
        scope.launch {
            val result = try {
                onFetchRetiredIntents(envId)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Throwable) {
                Result.failure(error)
            }
            isLoading = false
            result.fold(
                onSuccess = { items -> fetched = items },
                onFailure = { error -> fetchError = error.message ?: error::class.simpleName }
            )
        }
    }

    Button(
        onClick = { loadRetiredIntents() },
        enabled = !isLoading,
        modifier = Modifier
            .fillMaxWidth()
            .heightIn(min = AkortDimens.MinTarget)
            .testTag(buttonTag),
        colors = ButtonDefaults.buttonColors(
            containerColor = AkortColors.Tray,
            contentColor = AkortColors.Ink
        ),
        shape = RoundedCornerShape(10.dp)
    ) {
        Text(stringResource(R.string.inbox_retired_discard_action))
    }

    fetchError?.let { message ->
        AlertDialog(
            onDismissRequest = { fetchError = null },
            containerColor = AkortColors.Palette,
            title = {
                Text(
                    text = stringResource(R.string.inbox_retired_discard_dialog_title, envId),
                    color = AkortColors.Ink
                )
            },
            text = {
                Text(
                    text = stringResource(R.string.inbox_retired_fetch_failed, message),
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Body,
                    modifier = Modifier.testTag("${buttonTag}_error")
                )
            },
            dismissButton = {
                TextButton(onClick = { fetchError = null }) {
                    Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                }
            },
            confirmButton = {
                Button(
                    onClick = { loadRetiredIntents() },
                    enabled = !isLoading,
                    modifier = Modifier.testTag("${buttonTag}_retry"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Primary,
                        contentColor = AkortColors.OnPrimary
                    )
                ) {
                    Text(stringResource(R.string.inbox_retired_retry))
                }
            }
        )
    }

    fetched?.let { items ->
        val ids = items.map { it.clientRequestId }
        AlertDialog(
            onDismissRequest = { fetched = null },
            containerColor = AkortColors.Palette,
            title = {
                Text(
                    text = stringResource(R.string.inbox_retired_discard_dialog_title, envId),
                    color = AkortColors.Ink
                )
            },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    if (items.isEmpty()) {
                        Text(
                            text = stringResource(R.string.inbox_retired_discard_empty),
                            style = MaterialTheme.typography.bodyMedium,
                            color = AkortColors.Body
                        )
                    } else {
                        Text(
                            text = stringResource(R.string.inbox_retired_discard_summary, items.size),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                        items.forEach { item ->
                            Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                                Text(
                                    text = item.body,
                                    style = MaterialTheme.typography.bodyMedium,
                                    color = AkortColors.Ink,
                                    maxLines = 2,
                                    overflow = TextOverflow.Ellipsis
                                )
                                Text(
                                    text = stringResource(R.string.inbox_retired_discard_item_thread, item.threadId),
                                    style = MaterialTheme.typography.labelSmall,
                                    color = AkortColors.Tertiary,
                                    maxLines = 1,
                                    overflow = TextOverflow.Ellipsis
                                )
                            }
                        }
                    }
                }
            },
            dismissButton = {
                TextButton(onClick = { fetched = null }) {
                    Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        if (ids.isNotEmpty()) onDiscardRetiredIntents(envId, ids)
                        fetched = null
                    },
                    enabled = ids.isNotEmpty(),
                    modifier = Modifier.testTag("${buttonTag}_confirm"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Danger,
                        contentColor = AkortColors.Bg
                    )
                ) {
                    Text(stringResource(R.string.inbox_retired_discard_confirm))
                }
            }
        )
    }
}

@Composable
fun browserAttachmentLabel(attachment: BrowserTabAttachment): String = when (attachment) {
    BrowserTabAttachment.AkortTabGroup -> stringResource(R.string.inbox_attachment_akort_tab_group)
    BrowserTabAttachment.UserAttached -> stringResource(R.string.inbox_attachment_user_attached)
}

@Composable
fun externalOriginApprovalLabel(approval: ExternalOriginApproval): String = when (approval) {
    ExternalOriginApproval.NotRequired -> stringResource(R.string.inbox_external_not_required)
    ExternalOriginApproval.Pending -> stringResource(R.string.inbox_external_pending)
    ExternalOriginApproval.Approved -> stringResource(R.string.inbox_external_approved)
    ExternalOriginApproval.Denied -> stringResource(R.string.inbox_external_denied)
}

@Composable
fun designGateStateLabel(state: DesignGateState): String = when (state) {
    DesignGateState.Pending -> stringResource(R.string.inbox_gate_state_pending)
    DesignGateState.Approved -> stringResource(R.string.inbox_gate_state_approved)
    DesignGateState.Revise -> stringResource(R.string.inbox_gate_state_revise)
    DesignGateState.Waived -> stringResource(R.string.inbox_gate_state_waived)
}

@Composable
fun threadReadGranteeKindLabel(kind: ThreadReadGranteeKind): String = when (kind) {
    ThreadReadGranteeKind.Agent -> stringResource(R.string.inbox_grant_kind_agent)
    ThreadReadGranteeKind.Principal -> stringResource(R.string.inbox_grant_kind_principal)
}
