package dev.akort

import android.content.Context
import android.content.Intent
import android.content.pm.ApplicationInfo
import android.os.Build
import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.viewModels
import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.AccountTree
import androidx.compose.material.icons.outlined.Assignment
import androidx.compose.material.icons.outlined.Diamond
import androidx.compose.material.icons.outlined.Layers
import androidx.compose.material.icons.outlined.Tune
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationBarItemDefaults
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.ViewModel
import androidx.lifecycle.ViewModelProvider
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.bridge.AkortPushTokenBridge
import dev.akort.bridge.AndroidKeystoreSecretStore
import dev.akort.bridge.BackendMode
import dev.akort.bridge.DraftSlot
import dev.akort.bridge.FfiAkortMobileClient
import dev.akort.bridge.LazyUniFfiBridgeAdapter
import dev.akort.bridge.PushPrivacy
import dev.akort.bridge.ShadowAkortMobileClient
import dev.akort.bridge.SharedPreferencesHostPreference
import dev.akort.ffi.MobileDeepLinkTarget
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens
import dev.akort.theme.AkortTheme
import dev.akort.ui.AccountsScreen
import dev.akort.ui.InboxScreen
import dev.akort.ui.MissionsScreen
import dev.akort.ui.PlanPrActions
import dev.akort.ui.PlanPrScreen
import dev.akort.ui.SettingsScreen
import dev.akort.ui.ThreadScreen
import dev.akort.ui.TreeOutlineScreen
import dev.akort.ui.inbox.AccountsActions
import dev.akort.ui.inbox.InboxActions
import dev.akort.ui.inbox.SettingsActions
import java.io.File
import java.lang.reflect.Proxy
import java.util.UUID

enum class RootTab(val labelRes: Int, val icon: ImageVector, val tag: String) {
    Missions(R.string.tab_missions, Icons.Outlined.Layers, "nav.missions"),
    Tree(R.string.tab_tree, Icons.Outlined.AccountTree, "nav.tree"),
    PlanPr(R.string.tab_plan_pr, Icons.Outlined.Assignment, "nav.plan_pr"),
    NeedsYou(R.string.tab_needs_you, Icons.Outlined.Diamond, "nav.needs_you"),
    Settings(R.string.tab_settings, Icons.Outlined.Tune, "nav.settings")
}

class AkortMobileViewModelFactory(
    private val context: Context,
    private val launchIntent: Intent?
) : ViewModelProvider.Factory {
    @Suppress("UNCHECKED_CAST")
    override fun <T : ViewModel> create(modelClass: Class<T>): T {
        if (!modelClass.isAssignableFrom(AkortMobileViewModel::class.java)) {
            throw IllegalArgumentException("Unsupported ViewModel class: ${modelClass.name}")
        }
        val appContext = context.applicationContext
        val isDebuggable = (appContext.applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE) != 0
        val useShadowDev = isDebuggable && launchIntent?.getBooleanExtra(MainActivity.EXTRA_SHADOW_DEV, false) == true
        if (useShadowDev) {
            return AkortMobileViewModel(ShadowAkortMobileClient()) as T
        }
        val devicePrefs = appContext.getSharedPreferences(DEVICE_PREFS_NAME, Context.MODE_PRIVATE)
        val deviceId = devicePrefs.getString(KEY_DEVICE_ID, null)?.takeIf { it.isNotBlank() }
            ?: "android-${UUID.randomUUID()}".also { generated ->
                devicePrefs.edit().putString(KEY_DEVICE_ID, generated).apply()
            }
        val storageDir = File(appContext.filesDir, "akort").apply { mkdirs() }.absolutePath
        val principalId = if (isDebuggable) {
            launchIntent?.getStringExtra(MainActivity.EXTRA_PRINCIPAL_ID)?.trim()?.takeIf { it.isNotEmpty() }
                ?: DEFAULT_PRINCIPAL_ID
        } else {
            DEFAULT_PRINCIPAL_ID
        }
        val deviceLabel = "${Build.MANUFACTURER.orEmpty()} ${Build.MODEL.orEmpty()}".trim().ifEmpty { "Akort Android" }
        val directGrpcEndpoint = if (isDebuggable) {
            launchIntent?.getStringExtra(MainActivity.EXTRA_GRPC_ENDPOINT)?.trim()?.takeIf { it.isNotEmpty() }
        } else {
            null
        }
        val directEnvId = if (isDebuggable) {
            launchIntent?.getStringExtra(MainActivity.EXTRA_ENVIRONMENT_ID)?.trim()?.takeIf { it.isNotEmpty() }
                ?: DEFAULT_ENV_ID
        } else {
            DEFAULT_ENV_ID
        }
        val secretStore = AndroidKeystoreSecretStore(appContext)
        val adapter = LazyUniFfiBridgeAdapter(
            storageDir = storageDir,
            deviceId = deviceId,
            principalId = principalId,
            deviceLabel = deviceLabel,
            secretStore = secretStore,
            directGrpcEndpoint = directGrpcEndpoint,
            directEnvironmentId = directEnvId
        )
        val client = FfiAkortMobileClient(adapter.mode, adapter)
        return AkortMobileViewModel(
            client = client,
            lastHostPreference = SharedPreferencesHostPreference(appContext)
        ) as T
    }

    companion object {
        private const val DEVICE_PREFS_NAME = "dev.akort.device_prefs"
        private const val KEY_DEVICE_ID = "device_id"
        private const val DEFAULT_PRINCIPAL_ID = "principal-android"
        private const val DEFAULT_ENV_ID = "env-studio"
    }
}

class MainActivity : ComponentActivity() {
    private val viewModel: AkortMobileViewModel by viewModels {
        AkortMobileViewModelFactory(
            context = applicationContext,
            launchIntent = intent
        )
    }

    private var hasStartedOnce = false
    private val pushTokenListener: (String, PushPrivacy) -> Unit = { token, privacy ->
        viewModel.registerPushToken(token, privacy)
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        if (savedInstanceState == null) {
            handleIncomingIntent(intent)
        } else {
            savedInstanceState.getBundle(KEY_DRAFTS)?.let { viewModel.restoreSavedDrafts(readDrafts(it)) }
        }
        requestRuntimeFcmTokenIfAvailable()
        setContent {
            AkortTheme {
                AkortAppShell(viewModel = viewModel)
            }
        }
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putBundle(KEY_DRAFTS, writeDrafts(viewModel.savedDrafts()))
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        handleIncomingIntent(intent)
    }

    override fun onStart() {
        super.onStart()
        AkortPushTokenBridge.attach(pushTokenListener)
        if (hasStartedOnce || viewModel.isSyncSuspended()) {
            viewModel.resumeSync()
        }
        hasStartedOnce = true
    }

    override fun onStop() {
        AkortPushTokenBridge.detach(pushTokenListener)
        if (!isChangingConfigurations) {
            viewModel.suspendSync()
        }
        super.onStop()
    }

    private fun handleIncomingIntent(incoming: Intent?) {
        if (incoming == null) return
        val isDebuggable = (applicationInfo.flags and ApplicationInfo.FLAG_DEBUGGABLE) != 0
        if (isDebuggable) {
            val pushToken = incoming.getStringExtra(EXTRA_PUSH_TOKEN)?.trim()
            if (!pushToken.isNullOrEmpty()) {
                val privacy = when (incoming.getStringExtra(EXTRA_PUSH_PRIVACY)?.lowercase()) {
                    "typed" -> PushPrivacy.Typed
                    else -> PushPrivacy.Generic
                }
                AkortPushTokenBridge.onTokenReceived(pushToken, privacy)
            }
        }
        if (incoming.action == Intent.ACTION_VIEW && incoming.data?.scheme.equals("akort", ignoreCase = true)) {
            incoming.dataString?.let { url -> viewModel.handleDeepLink(url) }
        }
    }

    private fun requestRuntimeFcmTokenIfAvailable() {
        try {
            val messagingClass = Class.forName("com.google.firebase.messaging.FirebaseMessaging")
            val instance = messagingClass.getMethod("getInstance").invoke(null) ?: return
            val task = messagingClass.getMethod("getToken").invoke(instance) ?: return
            val listenerInterface = Class.forName("com.google.android.gms.tasks.OnSuccessListener")
            val proxy = Proxy.newProxyInstance(
                listenerInterface.classLoader,
                arrayOf(listenerInterface)
            ) { _, method, args ->
                if (method.name == "onSuccess") {
                    val token = args?.firstOrNull() as? String
                    if (!token.isNullOrBlank()) {
                        AkortPushTokenBridge.onTokenReceived(token, PushPrivacy.Generic)
                    }
                }
                null
            }
            task.javaClass.getMethod("addOnSuccessListener", listenerInterface).invoke(task, proxy)
        } catch (_: ClassNotFoundException) {
        } catch (_: ReflectiveOperationException) {
        } catch (_: SecurityException) {
        }
    }

    companion object {
        const val EXTRA_SHADOW_DEV = "AKORT_SHADOW_DEV"
        const val EXTRA_GRPC_ENDPOINT = "AKORT_GRPC_ENDPOINT"
        const val EXTRA_ENVIRONMENT_ID = "AKORT_ENVIRONMENT_ID"
        const val EXTRA_PRINCIPAL_ID = "AKORT_PRINCIPAL_ID"
        const val EXTRA_PUSH_TOKEN = "AKORT_PUSH_TOKEN"
        const val EXTRA_PUSH_PRIVACY = "AKORT_PUSH_PRIVACY"
    }
}

private const val KEY_DRAFTS = "dev.akort.drafts"

/** One inner bundle per host, so that a host id and a key never need a separator. */
internal fun writeDrafts(texts: Map<DraftSlot, String>): Bundle = Bundle().apply {
    texts.entries.groupBy { it.key.environmentId }.forEach { (environmentId, drafts) ->
        putBundle(environmentId, Bundle().apply { drafts.forEach { (slot, text) -> putString(slot.key, text) } })
    }
}

internal fun readDrafts(saved: Bundle): Map<DraftSlot, String> = buildMap {
    for (environmentId in saved.keySet()) {
        val drafts = saved.getBundle(environmentId) ?: continue
        for (key in drafts.keySet()) drafts.getString(key)?.let { put(DraftSlot(environmentId, key), it) }
    }
}

@Composable
fun AkortAppShell(viewModel: AkortMobileViewModel) {
    val state by viewModel.uiState.collectAsState()
    var currentTab by rememberSaveable { mutableStateOf(RootTab.Missions) }
    var activeThreadMissionId by rememberSaveable { mutableStateOf<String?>(null) }
    var activeThreadId by rememberSaveable { mutableStateOf<String?>(null) }
    var focusedTreeNodeId by rememberSaveable { mutableStateOf<String?>(null) }
    var showAccounts by rememberSaveable { mutableStateOf(false) }

    val activeThreadMission = state.missions.firstOrNull { it.id == activeThreadMissionId }
    val resolvedThreadId = activeThreadId ?: activeThreadMission?.rootThreadId
    val unresolvedNeedsYouCount = state.needsYouItems.count { it.desktopOutcome == null }

    var attemptedDeepLinkHostSwitch by remember(state.pendingDeepLink) { mutableStateOf<String?>(null) }

    LaunchedEffect(
        state.pendingDeepLink,
        state.missions,
        state.treeNodes,
        state.isBootstrapping,
        state.hasActiveSession,
        state.machines
    ) {
        val target = state.pendingDeepLink ?: return@LaunchedEffect
        val targetEnvId = when (target) {
            is MobileDeepLinkTarget.Mission -> target.environmentId
            is MobileDeepLinkTarget.Thread -> target.environmentId
            is MobileDeepLinkTarget.NeedsYou -> target.environmentId
            is MobileDeepLinkTarget.Pr -> target.environmentId
            is MobileDeepLinkTarget.Doc -> target.environmentId
        }?.takeIf { it.isNotBlank() }
        if (state.isBootstrapping) return@LaunchedEffect
        if (targetEnvId != null &&
            state.pairedHosts.any { it.envId == targetEnvId } &&
            state.machines.none { it.id == targetEnvId && it.isCurrent }
        ) {
            if (attemptedDeepLinkHostSwitch != targetEnvId) {
                attemptedDeepLinkHostSwitch = targetEnvId
                viewModel.connectHost(targetEnvId)
            }
            return@LaunchedEffect
        }
        when (target) {
            is MobileDeepLinkTarget.Mission -> {
                if (state.backendMode !is BackendMode.Shadow && !state.hasActiveSession) return@LaunchedEffect
                showAccounts = false
                activeThreadMissionId = null
                activeThreadId = null
                focusedTreeNodeId = null
                viewModel.openMissionTree(target.missionId)
                currentTab = RootTab.Tree
                viewModel.consumePendingDeepLink()
            }
            is MobileDeepLinkTarget.Thread -> {
                if (state.backendMode !is BackendMode.Shadow && !state.hasActiveSession) return@LaunchedEffect
                val resolvedMissionId = target.missionId
                    ?.takeIf { id -> state.missions.any { it.id == id } }
                    ?: state.missions.firstOrNull { it.rootThreadId == target.threadId }?.id
                    ?: state.treeNodes.firstOrNull { it.threadId == target.threadId }?.missionId
                    ?: state.missions.firstOrNull()?.id
                showAccounts = false
                activeThreadMissionId = resolvedMissionId
                activeThreadId = target.threadId
                viewModel.consumePendingDeepLink()
            }
            is MobileDeepLinkTarget.NeedsYou -> {
                showAccounts = false
                activeThreadMissionId = null
                activeThreadId = null
                currentTab = RootTab.NeedsYou
                viewModel.consumePendingDeepLink()
            }
            is MobileDeepLinkTarget.Pr -> {
                showAccounts = false
                activeThreadMissionId = null
                activeThreadId = null
                currentTab = RootTab.PlanPr
                viewModel.consumePendingDeepLink()
            }
            is MobileDeepLinkTarget.Doc -> {
                showAccounts = false
                activeThreadMissionId = null
                activeThreadId = null
                if (state.hasActiveSession) {
                    viewModel.refreshDocs(target.projectId)
                }
                currentTab = RootTab.Settings
                viewModel.consumePendingDeepLink()
            }
        }
    }

    val showConnectionBanner = state.backendMode !is BackendMode.Shadow && (
        state.connectionError != null ||
            (!state.hasActiveSession && !state.isBootstrapping && currentTab != RootTab.Settings && !showAccounts)
        )

    BackHandler(enabled = activeThreadMission != null || showAccounts) {
        when {
            activeThreadMission != null -> {
                activeThreadMissionId = null
                activeThreadId = null
            }
            showAccounts -> showAccounts = false
        }
    }

    Scaffold(
        modifier = Modifier
            .fillMaxSize()
            .background(AkortColors.Bg),
        containerColor = AkortColors.Bg,
        bottomBar = {
            if (activeThreadMission == null) {
                NavigationBar(
                    modifier = Modifier
                        .height(AkortDimens.NavBarHeight)
                        .testTag("root.nav_bar"),
                    containerColor = AkortColors.Nav,
                    tonalElevation = androidx.compose.ui.unit.Dp.Hairline
                ) {
                    RootTab.entries.forEach { tab ->
                        val selected = currentTab == tab && !showAccounts
                        NavigationBarItem(
                            modifier = Modifier.testTag(tab.tag),
                            selected = selected,
                            onClick = {
                                showAccounts = false
                                if (tab != RootTab.Tree) focusedTreeNodeId = null
                                currentTab = tab
                            },
                            icon = {
                                when {
                                    tab == RootTab.NeedsYou && unresolvedNeedsYouCount > 0 -> {
                                        BadgedBox(
                                            badge = {
                                                Badge(containerColor = AkortColors.StateNeedsYou, contentColor = AkortColors.Bg) {
                                                    Text(unresolvedNeedsYouCount.toString())
                                                }
                                            }
                                        ) {
                                            Icon(
                                                tab.icon,
                                                contentDescription = pluralStringResource(
                                                    R.plurals.needs_you_count,
                                                    unresolvedNeedsYouCount,
                                                    unresolvedNeedsYouCount
                                                )
                                            )
                                        }
                                    }
                                    tab == RootTab.PlanPr && state.pendingOutbox.isNotEmpty() -> {
                                        BadgedBox(
                                            badge = {
                                                Badge(containerColor = AkortColors.Accent, contentColor = AkortColors.Bg) {
                                                    Text(state.pendingOutbox.size.toString())
                                                }
                                            }
                                        ) {
                                            Icon(
                                                tab.icon,
                                                contentDescription = pluralStringResource(
                                                    R.plurals.queued_messages_count,
                                                    state.pendingOutbox.size,
                                                    state.pendingOutbox.size
                                                )
                                            )
                                        }
                                    }
                                    else -> {
                                        Icon(tab.icon, contentDescription = stringResource(tab.labelRes))
                                    }
                                }
                            },
                            label = { Text(stringResource(tab.labelRes)) },
                            colors = NavigationBarItemDefaults.colors(
                                selectedIconColor = AkortColors.Ink,
                                selectedTextColor = AkortColors.Ink,
                                unselectedIconColor = AkortColors.Muted,
                                unselectedTextColor = AkortColors.Muted,
                                indicatorColor = AkortColors.Tint
                            )
                        )
                    }
                }
            }
        }
    ) { innerPadding ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .background(AkortColors.Bg)
                .padding(innerPadding)
        ) {
            if (showConnectionBanner) {
                ConnectionStatusBanner(
                    errorMessage = state.connectionError,
                    hasPairedHosts = state.pairedHosts.isNotEmpty(),
                    isBootstrapping = state.isBootstrapping,
                    onRetry = { viewModel.retryBootstrap() },
                    onOpenPairing = {
                        showAccounts = false
                        activeThreadMissionId = null
                        activeThreadId = null
                        focusedTreeNodeId = null
                        currentTab = RootTab.Settings
                    }
                )
            }
            Box(
                modifier = Modifier
                    .weight(1f)
                    .fillMaxWidth()
            ) {
                when {
                    activeThreadMission != null && resolvedThreadId != null -> ThreadScreen(
                        state = state,
                        mission = activeThreadMission,
                        threadId = resolvedThreadId,
                        onBack = {
                            activeThreadMissionId = null
                            activeThreadId = null
                        },
                        onDraftChange = { token, text -> viewModel.updateDraft(token, text) },
                        onQueueMessage = { token -> viewModel.queueMessage(token) },
                        onDiscardDrafts = viewModel::discardDrafts,
                        onSendMessage = { token -> viewModel.sendMessage(token) },
                        onSteerAgent = { agentId, draft -> viewModel.steerAgent(agentId, draft) },
                        onStopAgent = { agentId -> viewModel.stopAgent(agentId) },
                        onPauseMission = { missionId -> viewModel.pauseMission(missionId) },
                        onResumeMission = { missionId -> viewModel.resumeMission(missionId) },
                        onResumeAll = { viewModel.resumeAllUnresolvedLeads() },
                        onDismissRecovery = { viewModel.dismissRecoveryBanner() },
                        onFetchArtifact = { artifactId, expectedSha256, maxBytes ->
                            viewModel.fetchArtifact(artifactId, expectedSha256, maxBytes)
                        },
                        onOpenSubtree = { nodeId ->
                            focusedTreeNodeId = nodeId
                            activeThreadMissionId = null
                            activeThreadId = null
                            viewModel.openMissionTree(activeThreadMission.id)
                            currentTab = RootTab.Tree
                        },
                        onApproveDesign = viewModel::approveDesign,
                        onReviseDesign = viewModel::reviseDesign,
                        onWaiveDesignGate = viewModel::waiveDesignGate,
                        onRefreshDesignGate = viewModel::refreshDesignGate,
                        onCancelOutboxEntry = viewModel::cancelOutboxEntry,
                        onEditOutboxEntry = viewModel::editOutboxEntry,
                        onFlushOutbox = viewModel::flushOutbox,
                        onOpenThreadLifecycle = { tid ->
                            viewModel.openThreadTranscript(tid)
                            viewModel.openThreadQueue(tid)
                        },
                        onCloseThreadLifecycle = { tid ->
                            viewModel.closeThreadTranscript(tid)
                            viewModel.closeThreadQueue(tid)
                        }
                    )

                    showAccounts -> AccountsScreen(
                        state = state,
                        onBack = { showAccounts = false },
                        onUpdateAccountStatus = { harnessId, accountId, status, drainPolicy ->
                            viewModel.updateAccountStatus(harnessId, accountId, status, drainPolicy)
                        },
                        onSaveFallbackPolicy = { viewModel.saveFallbackPolicy(it) },
                        actions = AccountsActions.from(viewModel)
                    )

                    else -> when (currentTab) {
                        RootTab.Missions -> MissionsScreen(
                            state = state,
                            onOpenMission = {
                                activeThreadMissionId = it.id
                                activeThreadId = it.rootThreadId
                            },
                            onOpenNeedsYou = { currentTab = RootTab.NeedsYou },
                            onResumeAll = { viewModel.resumeAllUnresolvedLeads() },
                            onDismissRecovery = { viewModel.dismissRecoveryBanner() },
                            onOpenTree = { mission ->
                                focusedTreeNodeId = null
                                viewModel.openMissionTree(mission.id)
                                currentTab = RootTab.Tree
                            }
                        )

                        RootTab.Tree -> TreeOutlineScreen(
                            state = state,
                            onOpenThread = {
                                val mission = state.missions.firstOrNull()
                                activeThreadMissionId = mission?.id
                                activeThreadId = mission?.rootThreadId
                            },
                            onDraftChange = viewModel::updateDraft,
                            onOpenNodeThread = { node ->
                                val mission = state.missions.firstOrNull { it.id == node.missionId }
                                    ?: state.missions.firstOrNull()
                                activeThreadMissionId = mission?.id
                                activeThreadId = node.threadId
                            },
                            onInspectLane = viewModel::inspectLane,
                            onAdoptAgent = viewModel::adoptAgent,
                            onRestartAgent = viewModel::restartAgent,
                            onFailbackAgent = viewModel::failbackAgent,
                            onApproveDesign = viewModel::approveDesign,
                            onReviseDesign = viewModel::reviseDesign,
                            onWaiveDesignGate = viewModel::waiveDesignGate,
                            onOpenMissionTree = viewModel::openMissionTree,
                            onStopAgent = { agentId -> viewModel.stopAgent(agentId) },
                            onSteerAgent = { agentId -> viewModel.steerAgent(agentId) },
                            focusedNodeId = focusedTreeNodeId,
                            onConsumeFocusedNode = { focusedTreeNodeId = null }
                        )

                        RootTab.PlanPr -> PlanPrScreen(
                            state = state,
                            actions = PlanPrActions.from(
                                viewModel = viewModel,
                                onOpenMissionTree = { mission ->
                                    focusedTreeNodeId = null
                                    viewModel.openMissionTree(mission.id)
                                    currentTab = RootTab.Tree
                                },
                                onOpenMissionThread = { mission ->
                                    activeThreadMissionId = mission.id
                                    activeThreadId = mission.rootThreadId
                                }
                            )
                        )

                        RootTab.NeedsYou -> InboxScreen(
                            state = state,
                            onSubmitAnswer = { requestId, answer, optionKey ->
                                viewModel.submitNeedsYouAnswer(requestId, answer, optionKey)
                            },
                            actions = InboxActions.from(viewModel)
                        )

                        RootTab.Settings -> SettingsScreen(
                            state = state,
                            onOpenAccounts = { showAccounts = true },
                            actions = SettingsActions.from(viewModel),
                            onRevokeDevice = viewModel::revokeDevice,
                            onRefreshPairedDevices = { viewModel.refreshPairedDevices() }
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun ConnectionStatusBanner(
    errorMessage: String?,
    hasPairedHosts: Boolean,
    isBootstrapping: Boolean,
    onRetry: () -> Unit,
    onOpenPairing: () -> Unit
) {
    val isError = errorMessage != null
    val titleRes = when {
        isError -> R.string.connection_error_title
        hasPairedHosts -> R.string.connection_disconnected_title
        else -> R.string.connection_unpaired_title
    }
    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .padding(horizontal = AkortDimens.SideGutter, vertical = 8.dp)
            .testTag("connection.status.banner"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = if (isError) AkortColors.Warn else AkortColors.Panel,
        border = BorderStroke(1.dp, if (isError) AkortColors.Danger.copy(alpha = 0.5f) else AkortColors.CardEdge)
    ) {
        Column(
            modifier = Modifier.padding(12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp)
        ) {
            Text(
                text = stringResource(titleRes),
                style = MaterialTheme.typography.titleMedium,
                color = AkortColors.Ink
            )
            Text(
                text = errorMessage ?: stringResource(R.string.connection_unpaired_body),
                style = MaterialTheme.typography.bodyMedium,
                color = AkortColors.Body
            )
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                Button(
                    onClick = onOpenPairing,
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("connection.error.pair"),
                    colors = ButtonDefaults.buttonColors(containerColor = AkortColors.Primary, contentColor = AkortColors.OnPrimary),
                    shape = RoundedCornerShape(12.dp)
                ) {
                    Text(stringResource(R.string.connection_pair_action))
                }
                OutlinedButton(
                    onClick = onRetry,
                    enabled = !isBootstrapping,
                    modifier = Modifier
                        .heightIn(min = AkortDimens.MinTarget)
                        .testTag("connection.error.retry"),
                    shape = RoundedCornerShape(12.dp)
                ) {
                    Text(stringResource(R.string.connection_retry), color = AkortColors.Ink)
                }
            }
        }
    }
}
