package dev.akort.ui.chat

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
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
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.DesignArtifactSource
import dev.akort.bridge.DesignGateRecord
import dev.akort.bridge.DesignGateState
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens

@Composable
fun DesignPreviewCard(
    gate: DesignGateRecord,
    isOffline: Boolean,
    onApprove: ((nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, contentDigest: String) -> Unit)? = null,
    onRevise: ((nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, feedback: String) -> Unit)? = null,
    onWaive: ((nodeId: String, reviewedStructuralRevision: Long, reason: String) -> Unit)? = null,
    onRefresh: ((nodeId: String) -> Unit)? = null,
    modifier: Modifier = Modifier
) {
    val artifact = gate.artifact
    val structuralRevision = gate.nodeStructuralRevision
    val metadataReady = artifact != null && structuralRevision != null && artifact.contentDigest.isNotBlank()
    val canApprove = metadataReady && !isOffline && onApprove != null
    val canRevise = metadataReady && !isOffline && onRevise != null
    val canWaive = structuralRevision != null && !isOffline && onWaive != null

    var revising by rememberSaveable(gate.nodeId) { mutableStateOf(false) }
    var waiving by rememberSaveable(gate.nodeId) { mutableStateOf(false) }
    var feedback by rememberSaveable(gate.nodeId) { mutableStateOf("") }
    var waiveReason by rememberSaveable(gate.nodeId) { mutableStateOf("") }

    Surface(
        modifier = modifier
            .fillMaxWidth()
            .testTag("design.preview.card.${gate.nodeId}"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, AkortColors.CardEdge)
    ) {
        Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                Text(
                    text = stringResource(R.string.design_preview_title),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink,
                    modifier = Modifier.weight(1f)
                )
                Text(
                    text = designStateLabel(gate.state),
                    style = MaterialTheme.typography.labelMedium,
                    color = designStateColor(gate.state),
                    modifier = Modifier
                        .testTag("design.preview.state.${gate.nodeId}")
                        .background(AkortColors.Tray, RoundedCornerShape(8.dp))
                        .padding(horizontal = 8.dp, vertical = 4.dp)
                )
            }

            val sourceText = when (val source = artifact?.source) {
                is DesignArtifactSource.Path -> stringResource(R.string.design_source_path, source.path)
                is DesignArtifactSource.ExternalRef -> stringResource(R.string.design_source_external_inert, source.externalRef)
                is DesignArtifactSource.Unknown, null -> stringResource(R.string.design_source_unknown)
            }
            Text(
                text = sourceText,
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Body
            )

            if (artifact != null) {
                Text(
                    text = stringResource(R.string.design_revision_label, artifact.revision),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
                Text(
                    text = stringResource(R.string.design_digest_label, artifact.contentDigest),
                    style = MaterialTheme.typography.labelSmall,
                    fontFamily = FontFamily.Monospace,
                    color = AkortColors.Tertiary
                )
            }
            if (structuralRevision != null) {
                Text(
                    text = stringResource(R.string.design_structural_revision, structuralRevision),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }

            if (!metadataReady) {
                Text(
                    text = stringResource(R.string.design_missing_metadata),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Danger
                )
            }

            gate.decidedBy?.takeIf { it.isNotBlank() }?.let { decidedBy ->
                Text(
                    text = stringResource(R.string.design_decided_by, decidedBy),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }
            gate.reason?.takeIf { it.isNotBlank() }?.let { reason ->
                Text(
                    text = reason,
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Body
                )
            }

            if (isOffline) {
                Text(
                    text = stringResource(R.string.design_offline_disabled),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }

            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically
            ) {
                Button(
                    onClick = {
                        val approve = onApprove ?: return@Button
                        if (artifact != null && structuralRevision != null) {
                            approve(gate.nodeId, structuralRevision, artifact.revision, artifact.contentDigest)
                        }
                    },
                    enabled = canApprove,
                    modifier = Modifier
                        .weight(1f)
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("design.preview.approve.${gate.nodeId}"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Primary,
                        contentColor = AkortColors.OnPrimary
                    ),
                    shape = RoundedCornerShape(12.dp)
                ) {
                    Text(stringResource(R.string.design_action_approve))
                }
                OutlinedButton(
                    onClick = {
                        revising = !revising
                        waiving = false
                    },
                    enabled = canRevise,
                    modifier = Modifier
                        .weight(1f)
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("design.preview.revise.${gate.nodeId}"),
                    shape = RoundedCornerShape(12.dp)
                ) {
                    Text(stringResource(R.string.design_action_revise))
                }
                OutlinedButton(
                    onClick = {
                        waiving = !waiving
                        revising = false
                    },
                    enabled = canWaive,
                    modifier = Modifier
                        .weight(1f)
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("design.preview.waive.${gate.nodeId}"),
                    shape = RoundedCornerShape(12.dp)
                ) {
                    Text(stringResource(R.string.design_action_waive))
                }
            }

            if (revising && onRevise != null) {
                OutlinedTextField(
                    value = feedback,
                    onValueChange = { feedback = it },
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("design.preview.revise.input.${gate.nodeId}"),
                    enabled = canRevise,
                    placeholder = { Text(stringResource(R.string.design_feedback_placeholder), color = AkortColors.Muted) },
                    colors = OutlinedTextFieldDefaults.colors(
                        focusedContainerColor = AkortColors.Composer,
                        unfocusedContainerColor = AkortColors.Composer,
                        focusedBorderColor = AkortColors.Focus,
                        unfocusedBorderColor = AkortColors.InputEdge,
                        focusedTextColor = AkortColors.Ink,
                        unfocusedTextColor = AkortColors.Ink
                    )
                )
                Button(
                    onClick = {
                        val revise = onRevise
                        val trimmed = feedback.trim()
                        if (artifact != null && structuralRevision != null && trimmed.isNotEmpty()) {
                            revise(gate.nodeId, structuralRevision, artifact.revision, trimmed)
                            revising = false
                            feedback = ""
                        }
                    },
                    enabled = canRevise && feedback.trim().isNotEmpty(),
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("design.preview.revise.submit.${gate.nodeId}"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Tray,
                        contentColor = AkortColors.Ink
                    ),
                    shape = RoundedCornerShape(12.dp)
                ) {
                    Text(stringResource(R.string.design_feedback_submit))
                }
            }

            if (waiving && onWaive != null) {
                OutlinedTextField(
                    value = waiveReason,
                    onValueChange = { waiveReason = it },
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("design.preview.waive.input.${gate.nodeId}"),
                    enabled = canWaive,
                    placeholder = { Text(stringResource(R.string.design_waive_placeholder), color = AkortColors.Muted) },
                    colors = OutlinedTextFieldDefaults.colors(
                        focusedContainerColor = AkortColors.Composer,
                        unfocusedContainerColor = AkortColors.Composer,
                        focusedBorderColor = AkortColors.Focus,
                        unfocusedBorderColor = AkortColors.InputEdge,
                        focusedTextColor = AkortColors.Ink,
                        unfocusedTextColor = AkortColors.Ink
                    )
                )
                Button(
                    onClick = {
                        val waive = onWaive
                        val trimmed = waiveReason.trim()
                        if (structuralRevision != null && trimmed.isNotEmpty()) {
                            waive(gate.nodeId, structuralRevision, trimmed)
                            waiving = false
                            waiveReason = ""
                        }
                    },
                    enabled = canWaive && waiveReason.trim().isNotEmpty(),
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("design.preview.waive.submit.${gate.nodeId}"),
                    colors = ButtonDefaults.buttonColors(
                        containerColor = AkortColors.Tray,
                        contentColor = AkortColors.Ink
                    ),
                    shape = RoundedCornerShape(12.dp)
                ) {
                    Text(stringResource(R.string.design_waive_submit))
                }
            }

            if (onRefresh != null) {
                TextButton(
                    onClick = { onRefresh(gate.nodeId) },
                    enabled = !isOffline,
                    modifier = Modifier.heightIn(min = AkortDimens.MinTarget)
                ) {
                    Text(stringResource(R.string.design_action_refresh), color = AkortColors.Accent)
                }
            }
        }
    }
}

@Composable
private fun designStateLabel(state: DesignGateState): String = when (state) {
    DesignGateState.Pending -> stringResource(R.string.design_state_pending)
    DesignGateState.Approved -> stringResource(R.string.design_state_approved)
    DesignGateState.Revise -> stringResource(R.string.design_state_revise)
    DesignGateState.Waived -> stringResource(R.string.design_state_waived)
}

@Composable
private fun designStateColor(state: DesignGateState) = when (state) {
    DesignGateState.Pending -> AkortColors.StateNeedsYou
    DesignGateState.Approved -> AkortColors.StateRunning
    DesignGateState.Revise -> AkortColors.Danger
    DesignGateState.Waived -> AkortColors.StateStopped
}
