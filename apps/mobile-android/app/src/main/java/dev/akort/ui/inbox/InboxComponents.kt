package dev.akort.ui.inbox

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.ApprovalDecision
import dev.akort.bridge.BrowserTabAttachment
import dev.akort.bridge.DesignGateState
import dev.akort.bridge.ExternalOriginApproval
import dev.akort.bridge.ModelApprovalBindingRecord
import dev.akort.bridge.ModelApprovalPolicyRecord
import dev.akort.bridge.NeedsYouKind
import dev.akort.bridge.ThreadReadGranteeKind
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens

data class InboxActions(
    val onApproveModel: (String, ModelApprovalBindingRecord) -> Unit = { _, _ -> },
    val onDenyModel: (String) -> Unit = {},
    val onSaveModelApprovalPolicy: (ModelApprovalPolicyRecord) -> Unit = {},
    val onAnswerBrowserOrigin: (String, ApprovalDecision) -> Unit = { _, _ -> },
    val onRefreshTabBindings: () -> Unit = {},
    val onApproveDesign: (String, Long, Long, String) -> Unit = { _, _, _, _ -> },
    val onReviseDesign: (String, Long, Long, String) -> Unit = { _, _, _, _ -> },
    val onWaiveDesignGate: (String, Long, String) -> Unit = { _, _, _ -> },
    val onRefreshDesignGate: (String) -> Unit = {},
    val onAdoptAgent: (String, String) -> Unit = { _, _ -> },
    val onCreateThreadReadGrant: (String, String, ThreadReadGranteeKind) -> Unit = { _, _, _ -> },
    val onRevokeThreadReadGrant: (String) -> Unit = {},
    val onRefreshThreadReadGrants: () -> Unit = {},
    val onEditOutboxEntry: (String, String) -> Unit = { _, _ -> },
    val onCancelOutboxEntry: (String) -> Unit = {},
    val onFlushOutbox: () -> Unit = {},
    val onDiscardRetiredIntents: (String) -> Unit = {}
) {
    companion object {
        fun from(viewModel: AkortMobileViewModel): InboxActions = InboxActions(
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
            onRevokeThreadReadGrant = viewModel::revokeThreadReadGrant,
            onRefreshThreadReadGrants = viewModel::refreshThreadReadGrants,
            onEditOutboxEntry = viewModel::editOutboxEntry,
            onCancelOutboxEntry = viewModel::cancelOutboxEntry,
            onFlushOutbox = viewModel::flushOutbox,
            onDiscardRetiredIntents = { envId -> viewModel.discardRetiredIntents(envId) }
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
