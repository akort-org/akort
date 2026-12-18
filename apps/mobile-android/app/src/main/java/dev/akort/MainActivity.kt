package dev.akort

import android.os.Bundle
import androidx.activity.ComponentActivity
import androidx.activity.compose.BackHandler
import androidx.activity.compose.setContent
import androidx.activity.viewModels
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.AccountTree
import androidx.compose.material.icons.outlined.Diamond
import androidx.compose.material.icons.outlined.Layers
import androidx.compose.material.icons.outlined.Tune
import androidx.compose.material3.Badge
import androidx.compose.material3.BadgedBox
import androidx.compose.material3.Icon
import androidx.compose.material3.NavigationBar
import androidx.compose.material3.NavigationBarItem
import androidx.compose.material3.NavigationBarItemDefaults
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import dev.akort.bridge.AkortMobileViewModel
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens
import dev.akort.theme.AkortTheme
import dev.akort.ui.AccountsScreen
import dev.akort.ui.InboxScreen
import dev.akort.ui.MissionsScreen
import dev.akort.ui.SettingsScreen
import dev.akort.ui.ThreadScreen
import dev.akort.ui.TreeOutlineScreen
import dev.akort.ui.inbox.AccountsActions
import dev.akort.ui.inbox.InboxActions
import dev.akort.ui.inbox.SettingsActions

enum class RootTab(val labelRes: Int, val icon: ImageVector, val tag: String) {
    Missions(R.string.tab_missions, Icons.Outlined.Layers, "nav.missions"),
    Tree(R.string.tab_tree, Icons.Outlined.AccountTree, "nav.tree"),
    NeedsYou(R.string.tab_needs_you, Icons.Outlined.Diamond, "nav.needs_you"),
    Settings(R.string.tab_settings, Icons.Outlined.Tune, "nav.settings")
}

class MainActivity : ComponentActivity() {
    private val viewModel: AkortMobileViewModel by viewModels()

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        setContent {
            AkortTheme {
                AkortAppShell(viewModel = viewModel)
            }
        }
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
                                currentTab = tab
                            },
                            icon = {
                                if (tab == RootTab.NeedsYou && unresolvedNeedsYouCount > 0) {
                                    BadgedBox(
                                        badge = {
                                            Badge(containerColor = AkortColors.StateNeedsYou, contentColor = AkortColors.Bg) {
                                                Text(unresolvedNeedsYouCount.toString())
                                            }
                                        }
                                    ) {
                                        Icon(tab.icon, contentDescription = stringResource(tab.labelRes))
                                    }
                                } else {
                                    Icon(tab.icon, contentDescription = stringResource(tab.labelRes))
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
        Box(
            modifier = Modifier
                .fillMaxSize()
                .background(AkortColors.Bg)
                .padding(innerPadding)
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
                    onDraftChange = { viewModel.updateDraft(resolvedThreadId, it) },
                    onQueueMessage = { viewModel.queueMessage(resolvedThreadId, it) },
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
                        focusedNodeId = focusedTreeNodeId,
                        onConsumeFocusedNode = { focusedTreeNodeId = null }
                    )

                    RootTab.NeedsYou -> InboxScreen(
                        state = state,
                        onSubmitAnswer = { requestId, answer ->
                            viewModel.submitNeedsYouAnswer(requestId, answer)
                        },
                        actions = InboxActions.from(viewModel)
                    )

                    RootTab.Settings -> SettingsScreen(
                        state = state,
                        onOpenAccounts = { showAccounts = true },
                        actions = SettingsActions.from(viewModel)
                    )
                }
            }
        }
    }
}
