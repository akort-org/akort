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
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.OutlinedTextFieldDefaults
import androidx.compose.material3.RadioButton
import androidx.compose.material3.RadioButtonDefaults
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.SwitchDefaults
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.unit.dp
import dev.akort.R
import dev.akort.bridge.AkortUiState
import dev.akort.bridge.ApprovalDecision
import dev.akort.bridge.DesignArtifactSource
import dev.akort.bridge.DesignGateRecord
import dev.akort.bridge.DesignGateState
import dev.akort.bridge.DraftKeys
import dev.akort.bridge.NeedsYouItem
import dev.akort.bridge.NeedsYouKind
import dev.akort.bridge.ThreadReadGranteeKind
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens
import dev.akort.ui.inbox.InboxActions
import dev.akort.ui.inbox.InboxErrorBanner
import dev.akort.ui.inbox.InboxKindPill
import dev.akort.ui.inbox.InboxOfflineBanner
import dev.akort.ui.inbox.InboxSectionHeader
import dev.akort.ui.inbox.OutboxPanel
import dev.akort.ui.inbox.browserAttachmentLabel
import dev.akort.ui.inbox.designGateStateLabel
import dev.akort.ui.inbox.externalOriginApprovalLabel
import dev.akort.ui.inbox.threadReadGranteeKindLabel

private enum class InboxFilter(val labelRes: Int) {
    All(R.string.inbox_filter_all),
    Blocking(R.string.inbox_filter_blocking),
    Other(R.string.inbox_filter_other),
    Models(R.string.inbox_filter_models),
    Browser(R.string.inbox_filter_browser),
    GatesGrants(R.string.inbox_filter_gates_grants)
}

@Composable
fun InboxScreen(
    state: AkortUiState,
    onSubmitAnswer: (String, String, String?) -> Unit,
    actions: InboxActions = InboxActions()
) {
    var filter by rememberSaveable { mutableStateOf(InboxFilter.All) }
    // What a dialog or a selection points at belongs to one host; the typed texts are in the draft store.
    val hostId = state.composerEnvironmentId
    val selectedOptionByRequest = remember(hostId) { mutableStateMapOf<String, String>() }
    var copiedRequestId by rememberSaveable { mutableStateOf<String?>(null) }
    val clipboard = LocalClipboardManager.current
    var reviseTarget by remember(hostId) { mutableStateOf<DesignGateRecord?>(null) }
    var waiveTarget by remember(hostId) { mutableStateOf<DesignGateRecord?>(null) }
    var showGrantDialog by remember(hostId) { mutableStateOf(false) }
    val grantThread = state.composerDraft(DraftKeys.GRANT_THREAD)
    val grantGrantee = state.composerDraft(DraftKeys.GRANT_GRANTEE)
    var grantKind by remember(hostId) { mutableStateOf(ThreadReadGranteeKind.Agent) }

    val sorted = state.needsYouItems.sortedWith(
        compareByDescending<NeedsYouItem> { it.isBlocking }.thenBy { it.requestId }
    )
    val filtered = when (filter) {
        InboxFilter.All -> sorted
        InboxFilter.Blocking -> sorted.filter { it.isBlocking }
        InboxFilter.Other -> sorted.filter { !it.isBlocking }
        InboxFilter.Models -> sorted.filter { it.kind == NeedsYouKind.ModelApproval }
        InboxFilter.Browser -> sorted.filter { it.kind == NeedsYouKind.BrowserOrigin }
        InboxFilter.GatesGrants -> sorted.filter { it.kind == NeedsYouKind.Grant }
    }
    val showModelPolicies = filter == InboxFilter.All || filter == InboxFilter.Models
    val showBrowserBindings = filter == InboxFilter.All || filter == InboxFilter.Browser
    val showGatesGrants = filter == InboxFilter.All || filter == InboxFilter.GatesGrants
    val showOutbox = state.pendingOutbox.isNotEmpty() ||
        state.isEnvironmentDisconnected ||
        state.pairedHosts.any { it.hasRetiredIntents }
    val hasSectionContent = (showModelPolicies && state.modelApprovalPolicies.isNotEmpty()) ||
        (showBrowserBindings && state.tabBindings.isNotEmpty()) ||
        (showGatesGrants && (state.designGates.isNotEmpty() || state.threadReadGrants.isNotEmpty() || state.planAdoptions.isNotEmpty()))
    val lastBridgeError = state.lastBridgeError

    LazyColumn(
        modifier = Modifier
            .fillMaxSize()
            .background(AkortColors.Bg)
            .padding(horizontal = AkortDimens.SideGutter)
            .testTag("inbox.list"),
        verticalArrangement = Arrangement.spacedBy(12.dp)
    ) {
        item(key = "inbox-title") {
            Text(
                text = stringResource(R.string.tab_needs_you),
                style = MaterialTheme.typography.titleLarge,
                color = AkortColors.Ink,
                modifier = Modifier.padding(top = 16.dp)
            )
        }

        if (lastBridgeError != null) {
            item(key = "inbox-error") {
                InboxErrorBanner(message = lastBridgeError)
            }
        }

        if (state.isEnvironmentDisconnected) {
            item(key = "inbox-offline") {
                InboxOfflineBanner()
            }
        }

        if (showOutbox) {
            item(key = "inbox-outbox") {
                OutboxPanel(state = state, actions = actions)
            }
        }

        item(key = "inbox-filters") {
            LazyRow(
                modifier = Modifier.testTag("inbox.filters"),
                horizontalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                items(InboxFilter.entries, key = { it.name }) { item ->
                    FilterChip(
                        selected = filter == item,
                        onClick = { filter = item },
                        modifier = Modifier
                            .heightIn(min = AkortDimens.FilterChipHeight)
                            .testTag("inbox.filter.${item.name}"),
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

        itemsIndexed(filtered, key = { _, item -> "needsyou-${item.requestId}" }) { index, item ->
            val selectedOpt = selectedOptionByRequest[item.requestId]
            val acceptsCustomReply = item.kind != NeedsYouKind.ActionPrompt
            val reply = state.composerDraft(DraftKeys.reply(item.requestId))
            val hasReply = acceptsCustomReply && reply.text.isNotBlank()
            val chosenOption = item.options.firstOrNull { it.id == selectedOpt }
            val isPrimaryHost = index == 0 && item.desktopOutcome == null
            val sendEnabled = (hasReply || chosenOption != null) && !state.isEnvironmentDisconnected
            val modelDetail = item.modelApproval
            val browserDetail = item.browserOrigin

            Surface(
                modifier = Modifier
                    .fillMaxWidth()
                    .testTag("inbox.card.${item.requestId}"),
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
                            text = stringResource(R.string.inbox_meta_project_mission, item.project, item.mission),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Accent
                        )
                        Text(
                            text = stringResource(R.string.inbox_meta_machine_age, item.machine, item.ageLabel),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Tertiary
                        )
                    }
                    InboxKindPill(kind = item.kind)
                    Text(item.title, style = MaterialTheme.typography.titleMedium, color = AkortColors.Ink)
                    Text(item.evidenceSummary, style = MaterialTheme.typography.bodyMedium, color = AkortColors.Body)

                    if (item.desktopOutcome != null) {
                        val outcome: String = item.desktopOutcome
                        Text(outcome, style = MaterialTheme.typography.labelMedium, color = AkortColors.StateDone)
                        Button(
                            onClick = {
                                clipboard.setText(AnnotatedString(outcome))
                                copiedRequestId = item.requestId
                            },
                            modifier = Modifier.heightIn(min = AkortDimens.MinTarget),
                            colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                            shape = RoundedCornerShape(12.dp)
                        ) {
                            Text(stringResource(if (copiedRequestId == item.requestId) R.string.inbox_copied else R.string.inbox_copy_unsent))
                        }
                    } else if (item.kind == NeedsYouKind.ModelApproval && modelDetail != null) {
                        val binding = modelDetail.binding
                        Text(stringResource(R.string.inbox_model_role_key, modelDetail.roleKey), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(stringResource(R.string.inbox_model_primary_model, modelDetail.primaryModel), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(stringResource(R.string.inbox_model_selected_model, binding.selectedModel), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(stringResource(R.string.inbox_model_reasoning_effort, binding.reasoningEffort), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(stringResource(R.string.inbox_model_route_spec, binding.routeSpec), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(stringResource(R.string.inbox_model_account_id, binding.accountId), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(stringResource(R.string.inbox_model_account_generation, binding.accountGeneration), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(stringResource(R.string.inbox_model_policy_revision, binding.policyRevision), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.fillMaxWidth()) {
                            Button(
                                onClick = { actions.onApproveModel(item.requestId, binding) },
                                enabled = !state.isEnvironmentDisconnected,
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("inbox.model.approve.${item.requestId}"),
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = if (isPrimaryHost) AkortColors.Primary else AkortColors.Tray,
                                    contentColor = if (isPrimaryHost) AkortColors.OnPrimary else AkortColors.Ink
                                ),
                                shape = RoundedCornerShape(12.dp)
                            ) { Text(stringResource(R.string.inbox_model_approve)) }
                            Button(
                                onClick = { actions.onDenyModel(item.requestId) },
                                enabled = !state.isEnvironmentDisconnected,
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("inbox.model.deny.${item.requestId}"),
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = AkortColors.Tray,
                                    contentColor = AkortColors.Danger
                                ),
                                shape = RoundedCornerShape(12.dp)
                            ) { Text(stringResource(R.string.inbox_model_deny)) }
                        }
                    } else if (item.kind == NeedsYouKind.BrowserOrigin && browserDetail != null) {
                        Text(stringResource(R.string.inbox_browser_tool, browserDetail.tool), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(stringResource(R.string.inbox_browser_target_origin, browserDetail.targetOrigin), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(browserDetail.summary, style = MaterialTheme.typography.labelMedium, color = AkortColors.Muted)
                        val browserBinding = browserDetail.binding
                        if (browserBinding != null) {
                            Text(stringResource(R.string.inbox_browser_tab_id, browserBinding.tabId), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                            Text(
                                text = stringResource(R.string.inbox_browser_attachment, browserAttachmentLabel(browserBinding.attachment)),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Body
                            )
                            Text(
                                text = stringResource(
                                    R.string.inbox_browser_external_approval,
                                    externalOriginApprovalLabel(browserBinding.externalOriginApproval)
                                ),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Body
                            )
                        }
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp), modifier = Modifier.fillMaxWidth()) {
                            Button(
                                onClick = { actions.onAnswerBrowserOrigin(item.requestId, ApprovalDecision.AllowOnce) },
                                enabled = !state.isEnvironmentDisconnected,
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("inbox.browser.allow_once.${item.requestId}"),
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = if (isPrimaryHost) AkortColors.Primary else AkortColors.Tray,
                                    contentColor = if (isPrimaryHost) AkortColors.OnPrimary else AkortColors.Ink
                                ),
                                shape = RoundedCornerShape(12.dp)
                            ) { Text(stringResource(R.string.inbox_browser_allow_once)) }
                            Button(
                                onClick = { actions.onAnswerBrowserOrigin(item.requestId, ApprovalDecision.AllowScope) },
                                enabled = !state.isEnvironmentDisconnected,
                                modifier = Modifier
                                    .weight(1f)
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("inbox.browser.allow_scope.${item.requestId}"),
                                colors = ButtonDefaults.buttonColors(
                                    containerColor = AkortColors.Tray,
                                    contentColor = AkortColors.Ink
                                ),
                                shape = RoundedCornerShape(12.dp)
                            ) { Text(stringResource(R.string.inbox_browser_allow_scope)) }
                        }
                        Button(
                            onClick = { actions.onAnswerBrowserOrigin(item.requestId, ApprovalDecision.Deny) },
                            enabled = !state.isEnvironmentDisconnected,
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("inbox.browser.deny.${item.requestId}"),
                            colors = ButtonDefaults.buttonColors(
                                containerColor = AkortColors.Tray,
                                contentColor = AkortColors.Danger
                            ),
                            shape = RoundedCornerShape(12.dp)
                        ) { Text(stringResource(R.string.inbox_browser_deny)) }
                    } else {
                        item.options.forEach { option ->
                            Row(
                                modifier = Modifier
                                    .fillMaxWidth()
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .clickable { selectedOptionByRequest[item.requestId] = option.id },
                                verticalAlignment = Alignment.CenterVertically
                            ) {
                                RadioButton(
                                    selected = selectedOpt == option.id,
                                    onClick = { selectedOptionByRequest[item.requestId] = option.id },
                                    colors = RadioButtonDefaults.colors(selectedColor = AkortColors.Primary, unselectedColor = AkortColors.Muted)
                                )
                                Text(option.label, style = MaterialTheme.typography.bodyMedium, color = AkortColors.Ink)
                            }
                        }

                        if (acceptsCustomReply) {
                            OutlinedTextField(
                                value = reply.text,
                                onValueChange = { value ->
                                    actions.onDraftChange(reply.token, value)
                                    if (value.isNotEmpty()) selectedOptionByRequest.remove(item.requestId)
                                },
                                modifier = Modifier.fillMaxWidth(),
                                shape = RoundedCornerShape(AkortDimens.ComposerRadius),
                                placeholder = { Text(stringResource(R.string.inbox_custom_placeholder), color = AkortColors.Muted) },
                                colors = OutlinedTextFieldDefaults.colors(
                                    focusedContainerColor = AkortColors.Composer,
                                    unfocusedContainerColor = AkortColors.Composer,
                                    focusedBorderColor = AkortColors.Focus,
                                    unfocusedBorderColor = AkortColors.InputEdge,
                                    focusedTextColor = AkortColors.Ink,
                                    unfocusedTextColor = AkortColors.Ink
                                )
                            )
                        }

                        Button(
                            onClick = {
                                if (hasReply) {
                                    actions.onSubmitReply(item.requestId, reply.token)
                                } else if (chosenOption != null) {
                                    onSubmitAnswer(item.requestId, chosenOption.label, chosenOption.id)
                                }
                            },
                            enabled = sendEnabled,
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("inbox.send.${item.requestId}"),
                            colors = ButtonDefaults.buttonColors(
                                containerColor = if (isPrimaryHost) AkortColors.Primary else AkortColors.Tray,
                                contentColor = if (isPrimaryHost) AkortColors.OnPrimary else AkortColors.Ink
                            ),
                            shape = RoundedCornerShape(12.dp)
                        ) {
                            Text(stringResource(R.string.inbox_send_answer))
                        }
                    }
                }
            }
        }

        if (filtered.isEmpty() && !hasSectionContent) {
            item(key = "inbox-empty") {
                Text(
                    text = stringResource(R.string.inbox_empty),
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Muted
                )
            }
        }

        if (showModelPolicies) {
            item(key = "inbox-model-policies-header") {
                InboxSectionHeader(title = stringResource(R.string.inbox_section_model_policies))
            }
            if (state.modelApprovalPolicies.isEmpty()) {
                item(key = "inbox-model-policies-empty") {
                    Text(
                        text = stringResource(R.string.inbox_section_model_policies_empty),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                }
            }
            items(state.modelApprovalPolicies, key = { "policy-${it.roleKey}-${it.modelKey}" }) { policy ->
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("inbox.model_policy.${policy.roleKey}.${policy.modelKey}"),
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
                            Column(modifier = Modifier.weight(1f)) {
                                Text(
                                    text = stringResource(R.string.inbox_model_policy_role_model, policy.roleKey, policy.modelKey),
                                    style = MaterialTheme.typography.titleMedium,
                                    color = AkortColors.Ink
                                )
                                Text(
                                    text = policy.minRemainingQuotaPct?.let { quotaPct ->
                                        stringResource(R.string.inbox_model_policy_min_quota, quotaPct)
                                    } ?: stringResource(R.string.inbox_model_policy_min_quota_none),
                                    style = MaterialTheme.typography.labelMedium,
                                    color = AkortColors.Muted
                                )
                                Text(
                                    text = stringResource(R.string.inbox_model_policy_revision, policy.policyRevision),
                                    style = MaterialTheme.typography.labelSmall,
                                    color = AkortColors.Tertiary
                                )
                            }
                            Column(horizontalAlignment = Alignment.CenterHorizontally) {
                                Switch(
                                    checked = policy.requireOwnerApproval,
                                    onCheckedChange = { checked ->
                                        actions.onSaveModelApprovalPolicy(policy.copy(requireOwnerApproval = checked))
                                    },
                                    enabled = !state.isEnvironmentDisconnected,
                                    modifier = Modifier.testTag("inbox.model_policy.toggle.${policy.roleKey}.${policy.modelKey}"),
                                    colors = SwitchDefaults.colors(
                                        checkedThumbColor = AkortColors.OnPrimary,
                                        checkedTrackColor = AkortColors.Primary,
                                        uncheckedThumbColor = AkortColors.Muted,
                                        uncheckedTrackColor = AkortColors.Raised
                                    )
                                )
                                Text(
                                    text = stringResource(R.string.inbox_model_policy_require_approval),
                                    style = MaterialTheme.typography.labelSmall,
                                    color = AkortColors.Muted
                                )
                            }
                        }
                    }
                }
            }
        }

        if (showBrowserBindings) {
            item(key = "inbox-browser-bindings-header") {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    InboxSectionHeader(title = stringResource(R.string.inbox_section_browser_bindings))
                    Button(
                        onClick = { actions.onRefreshTabBindings() },
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("inbox.browser_bindings.refresh"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                        shape = RoundedCornerShape(12.dp)
                    ) { Text(stringResource(R.string.inbox_browser_bindings_refresh)) }
                }
            }
            if (state.tabBindings.isEmpty()) {
                item(key = "inbox-browser-bindings-empty") {
                    Text(
                        text = stringResource(R.string.inbox_section_browser_bindings_empty),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                }
            }
            items(state.tabBindings, key = { "binding-${it.id}" }) { binding ->
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("inbox.browser_binding.${binding.id}"),
                    shape = RoundedCornerShape(AkortDimens.CardRadius),
                    color = AkortColors.Panel,
                    border = BorderStroke(1.dp, AkortColors.CardEdge)
                ) {
                    Column(modifier = Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text(
                            text = stringResource(R.string.inbox_binding_origin, binding.origin),
                            style = MaterialTheme.typography.titleMedium,
                            color = AkortColors.Ink
                        )
                        Text(stringResource(R.string.inbox_binding_tab, binding.tabId), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(stringResource(R.string.inbox_binding_actor, binding.actorId), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(
                            text = stringResource(R.string.inbox_binding_attachment, browserAttachmentLabel(binding.attachment)),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Body
                        )
                        Text(
                            text = stringResource(R.string.inbox_binding_external_approval, externalOriginApprovalLabel(binding.externalOriginApproval)),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Body
                        )
                    }
                }
            }
        }

        if (showGatesGrants) {
            item(key = "inbox-design-gates-header") {
                InboxSectionHeader(title = stringResource(R.string.inbox_section_design_gates))
            }
            if (state.designGates.isEmpty()) {
                item(key = "inbox-design-gates-empty") {
                    Text(
                        text = stringResource(R.string.inbox_section_design_gates_empty),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                }
            }
            items(state.designGates, key = { "gate-${it.nodeId}" }) { gate ->
                val structuralRev = gate.nodeStructuralRevision
                val gateControlsEnabled = !state.isEnvironmentDisconnected && structuralRev != null
                val artifact = gate.artifact
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("inbox.design_gate.${gate.nodeId}"),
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
                            Button(
                                onClick = { actions.onRefreshDesignGate(gate.nodeId) },
                                modifier = Modifier
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("inbox.design_gate.refresh.${gate.nodeId}"),
                                colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                                shape = RoundedCornerShape(10.dp)
                            ) { Text(stringResource(R.string.inbox_gate_refresh)) }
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
                            Text(
                                text = stringResource(R.string.inbox_gate_artifact_revision, artifact.revision),
                                style = MaterialTheme.typography.labelSmall,
                                color = AkortColors.Tertiary
                            )
                        }
                        if (gate.decidedBy != null) {
                            val decidedBy: String = gate.decidedBy
                            Text(
                                text = stringResource(R.string.inbox_gate_decided_by, decidedBy),
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Muted
                            )
                        }
                        if (gate.reason != null) {
                            val reason: String = gate.reason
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
                                        val rev = structuralRev
                                        if (rev != null) {
                                            actions.onApproveDesign(gate.nodeId, rev, artifact.revision, artifact.contentDigest)
                                        }
                                    },
                                    enabled = gateControlsEnabled,
                                    modifier = Modifier
                                        .weight(1f)
                                        .heightIn(min = AkortDimens.MinTarget)
                                        .testTag("inbox.design_gate.approve.${gate.nodeId}"),
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = AkortColors.Tray,
                                        contentColor = AkortColors.Ink
                                    ),
                                    shape = RoundedCornerShape(10.dp)
                                ) { Text(stringResource(R.string.inbox_gate_approve)) }
                            }
                            if (artifact != null) {
                                Button(
                                    onClick = {
                                        reviseTarget = gate
                                    },
                                    enabled = gateControlsEnabled,
                                    modifier = Modifier
                                        .weight(1f)
                                        .heightIn(min = AkortDimens.MinTarget)
                                        .testTag("inbox.design_gate.revise.${gate.nodeId}"),
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = AkortColors.Tray,
                                        contentColor = AkortColors.Ink
                                    ),
                                    shape = RoundedCornerShape(10.dp)
                                ) { Text(stringResource(R.string.inbox_gate_revise)) }
                            }
                            if (gate.state != DesignGateState.Waived) {
                                Button(
                                    onClick = {
                                        waiveTarget = gate
                                    },
                                    enabled = gateControlsEnabled,
                                    modifier = Modifier
                                        .weight(1f)
                                        .heightIn(min = AkortDimens.MinTarget)
                                        .testTag("inbox.design_gate.waive.${gate.nodeId}"),
                                    colors = ButtonDefaults.buttonColors(
                                        containerColor = AkortColors.Tray,
                                        contentColor = AkortColors.Danger
                                    ),
                                    shape = RoundedCornerShape(10.dp)
                                ) { Text(stringResource(R.string.inbox_gate_waive)) }
                            }
                        }
                    }
                }
            }

            item(key = "inbox-thread-grants-header") {
                Row(
                    modifier = Modifier.fillMaxWidth(),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    InboxSectionHeader(title = stringResource(R.string.inbox_section_thread_grants))
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        Button(
                            onClick = { actions.onRefreshThreadReadGrants() },
                            modifier = Modifier
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("inbox.grant.refresh"),
                            colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                            shape = RoundedCornerShape(10.dp)
                        ) { Text(stringResource(R.string.inbox_grant_refresh)) }
                        Button(
                            onClick = {
                                grantKind = ThreadReadGranteeKind.Agent
                                showGrantDialog = true
                            },
                            enabled = !state.isEnvironmentDisconnected,
                            modifier = Modifier
                                .heightIn(min = AkortDimens.MinTarget)
                                .testTag("inbox.grant.create"),
                            colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                            shape = RoundedCornerShape(10.dp)
                        ) { Text(stringResource(R.string.inbox_grant_create)) }
                    }
                }
            }
            if (state.threadReadGrants.isEmpty()) {
                item(key = "inbox-thread-grants-empty") {
                    Text(
                        text = stringResource(R.string.inbox_section_thread_grants_empty),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                }
            }
            items(state.threadReadGrants, key = { "grant-${it.id}" }) { grant ->
                val active = grant.revokedAtMs == null
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("inbox.grant.${grant.id}"),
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
                                text = stringResource(R.string.inbox_grant_thread, grant.threadId),
                                style = MaterialTheme.typography.titleMedium,
                                color = AkortColors.Ink
                            )
                            Text(
                                text = stringResource(
                                    if (active) R.string.inbox_grant_status_active else R.string.inbox_grant_status_revoked
                                ),
                                style = MaterialTheme.typography.labelMedium,
                                color = if (active) AkortColors.StateRunning else AkortColors.Danger
                            )
                        }
                        Text(stringResource(R.string.inbox_grant_grantee, grant.granteeId), style = MaterialTheme.typography.labelMedium, color = AkortColors.Body)
                        Text(
                            text = stringResource(R.string.inbox_grant_kind, threadReadGranteeKindLabel(grant.granteeKind)),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Body
                        )
                        Text(stringResource(R.string.inbox_grant_granted_by, grant.grantedBy), style = MaterialTheme.typography.labelMedium, color = AkortColors.Muted)
                        if (active) {
                            Button(
                                onClick = { actions.onRevokeThreadReadGrant(grant.id) },
                                enabled = !state.isEnvironmentDisconnected,
                                modifier = Modifier
                                    .heightIn(min = AkortDimens.MinTarget)
                                    .testTag("inbox.grant.revoke.${grant.id}"),
                                colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Danger),
                                shape = RoundedCornerShape(10.dp)
                            ) { Text(stringResource(R.string.inbox_grant_revoke)) }
                        } else {
                            val hasActiveDuplicate = state.threadReadGrants.any { other ->
                                other.revokedAtMs == null &&
                                    other.threadId == grant.threadId &&
                                    other.granteeId == grant.granteeId &&
                                    other.granteeKind == grant.granteeKind
                            }
                            if (!hasActiveDuplicate) {
                                Button(
                                    onClick = {
                                        actions.onCreateThreadReadGrant(grant.threadId, grant.granteeId, grant.granteeKind)
                                    },
                                    enabled = !state.isEnvironmentDisconnected,
                                    modifier = Modifier
                                        .heightIn(min = AkortDimens.MinTarget)
                                        .testTag("inbox.grant.regrant.${grant.id}"),
                                    colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Tray, contentColor = AkortColors.Ink),
                                    shape = RoundedCornerShape(10.dp)
                                ) { Text(stringResource(R.string.inbox_grant_regrant)) }
                            }
                        }
                    }
                }
            }

            item(key = "inbox-plan-adoptions-header") {
                InboxSectionHeader(title = stringResource(R.string.inbox_section_plan_adoptions))
            }
            if (state.planAdoptions.isEmpty()) {
                item(key = "inbox-plan-adoptions-empty") {
                    Text(
                        text = stringResource(R.string.inbox_section_plan_adoptions_empty),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                }
            }
            items(state.planAdoptions, key = { "adoption-${it.nodeId}-${it.agentId}" }) { adoption ->
                Surface(
                    modifier = Modifier
                        .fillMaxWidth()
                        .testTag("inbox.adoption.${adoption.nodeId}.${adoption.agentId}"),
                    shape = RoundedCornerShape(12.dp),
                    color = AkortColors.Raised,
                    border = BorderStroke(1.dp, AkortColors.Hairline)
                ) {
                    Column(modifier = Modifier.padding(10.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(
                            text = stringResource(R.string.inbox_adoption_node, adoption.nodeId),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Body
                        )
                        Text(
                            text = stringResource(R.string.inbox_adoption_agent, adoption.agentId),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Body
                        )
                        if (adoption.adoptedAtSha.isNotEmpty()) {
                            Text(
                                text = stringResource(R.string.inbox_adoption_sha, adoption.adoptedAtSha),
                                style = MaterialTheme.typography.labelSmall,
                                color = AkortColors.Muted
                            )
                        }
                    }
                }
            }
        }

        item(key = "inbox-bottom-spacer") { Spacer(Modifier.height(16.dp)) }
    }

    reviseTarget?.let { gate ->
        val feedback = state.composerDraft(DraftKeys.reviseFeedback(gate.nodeId))
        val artifact = gate.artifact
        val structuralRev = gate.nodeStructuralRevision
        if (artifact != null && structuralRev != null) {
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
                            .testTag("inbox.design_gate.revise_input"),
                        placeholder = { Text(stringResource(R.string.inbox_gate_revise_dialog_label), color = AkortColors.Muted) },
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
                    TextButton(onClick = { reviseTarget = null }) {
                        Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                    }
                },
                confirmButton = {
                    Button(
                        onClick = {
                            actions.onReviseDesign(gate.nodeId, structuralRev, artifact.revision, feedback.token)
                            reviseTarget = null
                        },
                        enabled = !state.isEnvironmentDisconnected && feedback.text.isNotBlank(),
                        modifier = Modifier.testTag("inbox.design_gate.revise_submit"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary)
                    ) { Text(stringResource(R.string.common_save)) }
                }
            )
        }
    }

    waiveTarget?.let { gate ->
        val reason = state.composerDraft(DraftKeys.waiveReason(gate.nodeId))
        val structuralRev = gate.nodeStructuralRevision
        if (structuralRev != null) {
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
                            .testTag("inbox.design_gate.waive_input"),
                        placeholder = { Text(stringResource(R.string.inbox_gate_waive_dialog_label), color = AkortColors.Muted) },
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
                    TextButton(onClick = { waiveTarget = null }) {
                        Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                    }
                },
                confirmButton = {
                    Button(
                        onClick = {
                            actions.onWaiveDesignGate(gate.nodeId, structuralRev, reason.token)
                            waiveTarget = null
                        },
                        enabled = !state.isEnvironmentDisconnected && reason.text.isNotBlank(),
                        modifier = Modifier.testTag("inbox.design_gate.waive_submit"),
                        colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary)
                    ) { Text(stringResource(R.string.common_save)) }
                }
            )
        }
    }

    if (showGrantDialog) {
        AlertDialog(
            onDismissRequest = { showGrantDialog = false },
            containerColor = AkortColors.Palette,
            title = { Text(stringResource(R.string.inbox_grant_create_dialog_title), color = AkortColors.Ink) },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(10.dp)) {
                    OutlinedTextField(
                        value = grantThread.text,
                        onValueChange = { actions.onDraftChange(grantThread.token, it) },
                        singleLine = true,
                        modifier = Modifier
                            .fillMaxWidth()
                            .testTag("inbox.grant.create_thread_id"),
                        placeholder = { Text(stringResource(R.string.inbox_grant_create_thread_id), color = AkortColors.Muted) },
                        colors = OutlinedTextFieldDefaults.colors(
                            focusedContainerColor = AkortColors.Composer,
                            unfocusedContainerColor = AkortColors.Composer,
                            focusedBorderColor = AkortColors.Focus,
                            unfocusedBorderColor = AkortColors.InputEdge,
                            focusedTextColor = AkortColors.Ink,
                            unfocusedTextColor = AkortColors.Ink
                        )
                    )
                    OutlinedTextField(
                        value = grantGrantee.text,
                        onValueChange = { actions.onDraftChange(grantGrantee.token, it) },
                        singleLine = true,
                        modifier = Modifier
                            .fillMaxWidth()
                            .testTag("inbox.grant.create_grantee_id"),
                        placeholder = { Text(stringResource(R.string.inbox_grant_create_grantee_id), color = AkortColors.Muted) },
                        colors = OutlinedTextFieldDefaults.colors(
                            focusedContainerColor = AkortColors.Composer,
                            unfocusedContainerColor = AkortColors.Composer,
                            focusedBorderColor = AkortColors.Focus,
                            unfocusedBorderColor = AkortColors.InputEdge,
                            focusedTextColor = AkortColors.Ink,
                            unfocusedTextColor = AkortColors.Ink
                        )
                    )
                    Text(
                        text = stringResource(R.string.inbox_grant_create_kind),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                    ThreadReadGranteeKind.entries.forEach { kind ->
                        Row(
                            modifier = Modifier
                                .fillMaxWidth()
                                .heightIn(min = AkortDimens.MinTarget)
                                .clickable { grantKind = kind }
                                .testTag("inbox.grant.create_kind.${kind.name}"),
                            verticalAlignment = Alignment.CenterVertically
                        ) {
                            RadioButton(
                                selected = grantKind == kind,
                                onClick = { grantKind = kind },
                                colors = RadioButtonDefaults.colors(selectedColor = AkortColors.Primary, unselectedColor = AkortColors.Muted)
                            )
                            Text(threadReadGranteeKindLabel(kind), style = MaterialTheme.typography.bodyMedium, color = AkortColors.Ink)
                        }
                    }
                }
            },
            dismissButton = {
                TextButton(onClick = { showGrantDialog = false }) {
                    Text(stringResource(R.string.common_cancel), color = AkortColors.Muted)
                }
            },
            confirmButton = {
                Button(
                    onClick = {
                        actions.onCreateTypedThreadReadGrant(grantThread.token, grantGrantee.token, grantKind)
                        showGrantDialog = false
                    },
                    enabled = !state.isEnvironmentDisconnected && grantThread.text.isNotBlank() && grantGrantee.text.isNotBlank(),
                    modifier = Modifier.testTag("inbox.grant.create_submit"),
                    colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary)
                ) { Text(stringResource(R.string.inbox_grant_create_submit)) }
            }
        )
    }
}
