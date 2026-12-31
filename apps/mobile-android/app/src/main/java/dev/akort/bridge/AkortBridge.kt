package dev.akort.bridge

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import androidx.lifecycle.ViewModel
import androidx.lifecycle.viewModelScope
import dev.akort.ffi.MobileDeepLinkTarget
import dev.akort.ffi.MobileException
import dev.akort.ffi.MobileMarker
import dev.akort.ffi.MobilePairedDevice
import dev.akort.ffi.SecureSecretStore
import dev.akort.theme.AgentState
import dev.akort.theme.ReconnectingOverlay
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import java.security.KeyStore
import java.security.MessageDigest
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

sealed interface BackendMode {
    data object Shadow : BackendMode
    data class Grpc(val endpoint: String) : BackendMode
}

enum class EnvironmentTransport(val label: String) {
    Local("Local"),
    Lan("LAN"),
    Tailscale("Tailscale"),
    Ssh("SSH"),
    SelfHostedRelay("Self-hosted relay")
}

enum class AccountLifecycleStatus(val wireName: String, val displayName: String) {
    Active("ACCOUNT_STATUS_ACTIVE", "Active"),
    Cooldown("ACCOUNT_STATUS_COOLDOWN", "Cooldown"),
    Draining("ACCOUNT_STATUS_DRAINING", "Draining"),
    Disabled("ACCOUNT_STATUS_DISABLED", "Disabled"),
    Disconnected("ACCOUNT_STATUS_DISCONNECTED", "Disconnected")
}

enum class AccountDrainPolicy(val wireName: String) {
    KeepPins("ACCOUNT_DRAIN_KEEP_PINS"),
    ForceMigratePins("ACCOUNT_DRAIN_FORCE_MIGRATE_PINS")
}

enum class FailbackPolicy(val title: String, val subtitle: String) {
    NewAgentsImmediately(
        "New agents immediately",
        "Return new launches to primary on recovery while preserving active pins."
    ),
    NextTurn(
        "Next turn",
        "Switch eligible work at the next safe turn boundary."
    ),
    Manual(
        "Manual",
        "Require an explicit switch bound to the current pin generation."
    )
}

enum class RecoveryOutcomeStatus {
    RESUMED,
    STILL_PAUSED,
    FAILED_RETRYABLE,
    SKIPPED
}

enum class CapabilitySupport(val glyph: String, val accessibleLabel: String) {
    Supported("●", "Supported"),
    Partial("◐", "Partial"),
    Unavailable("—", "Unavailable"),
    Unknown("?", "Unknown")
}

data class PageInfo(
    val nextPageToken: String?,
    val hasMore: Boolean
)

data class RecoveryBatch(
    val recoveryId: String,
    val revision: Long,
    val createdAtMs: Long,
    val totalLeads: Int,
    val unresolvedCount: Int
)

data class RecoveryLeadOutcome(
    val leadId: String,
    val status: RecoveryOutcomeStatus,
    val errorClass: String? = null,
    val detail: String
)

data class RecoveryLeadEntry(
    val leadId: String,
    val title: String,
    val missionName: String,
    val unresolved: Boolean,
    val eligible: Boolean,
    val lastOutcome: RecoveryLeadOutcome? = null
)

data class RecoveryLeadPage(
    val leads: List<RecoveryLeadEntry>,
    val pageInfo: PageInfo
)

data class ResumeAllResponse(
    val recoveryId: String,
    val outcomes: List<RecoveryLeadOutcome>,
    val pageInfo: PageInfo,
    val remainingUnresolved: Int
)

data class MissionRow(
    val id: String,
    val project: String,
    val title: String,
    val hostBadge: String,
    val state: AgentState,
    val overlay: ReconnectingOverlay?,
    val activeAgentCount: Int,
    val updatedLabel: String,
    val rootThreadId: String,
    val rootAgentId: String = "",
    val pausePhase: String = ""
) {
    val isPaused: Boolean
        get() = pausePhase.equals("Paused", ignoreCase = true) ||
            pausePhase.equals("PausePending", ignoreCase = true)
}

enum class SteerMethod(val wireName: String) {
    SendNow("SEND_NOW"),
    SafeRestart("SAFE_RESTART")
}

interface LastHostPreference {
    fun getLastHostId(): String?
    fun setLastHostId(envId: String?)
}

class SharedPreferencesHostPreference(context: Context) : LastHostPreference {
    private val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

    override fun getLastHostId(): String? = prefs.getString(KEY_LAST_HOST_ID, null)?.takeIf { it.isNotBlank() }

    override fun setLastHostId(envId: String?) {
        prefs.edit().apply {
            if (envId.isNullOrBlank()) remove(KEY_LAST_HOST_ID) else putString(KEY_LAST_HOST_ID, envId)
        }.apply()
    }

    companion object {
        private const val PREFS_NAME = "dev.akort.host_prefs"
        private const val KEY_LAST_HOST_ID = "last_connected_env_id"
    }
}

class AndroidKeystoreSecretStore(context: Context) : SecureSecretStore {
    private val lock = Any()
    private val prefs = context.applicationContext.getSharedPreferences(PREFS_NAME, Context.MODE_PRIVATE)

    private fun getOrCreateKey(): SecretKey {
        val keyStore = KeyStore.getInstance(KEYSTORE_PROVIDER).apply { load(null) }
        if (keyStore.containsAlias(KEY_ALIAS)) {
            val entry = keyStore.getEntry(KEY_ALIAS, null) as? KeyStore.SecretKeyEntry
                ?: throw MobileException.Storage("Keystore alias $KEY_ALIAS is not a SecretKey")
            return entry.secretKey
        }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE_PROVIDER)
        val spec = KeyGenParameterSpec.Builder(
            KEY_ALIAS,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT
        )
            .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
            .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
            .setKeySize(256)
            .setRandomizedEncryptionRequired(true)
            .build()
        generator.init(spec)
        return generator.generateKey()
    }

    override fun getSecret(key: String): String? = synchronized(lock) {
        if (key.isBlank()) throw MobileException.Storage("Secret key must not be blank")
        val encoded = prefs.getString(key, null) ?: return@synchronized null
        try {
            val combined = Base64.decode(encoded, Base64.NO_WRAP)
            if (combined.size <= GCM_IV_BYTES) {
                throw MobileException.Storage("Corrupted secret payload for key '$key'")
            }
            val iv = combined.copyOfRange(0, GCM_IV_BYTES)
            val ciphertext = combined.copyOfRange(GCM_IV_BYTES, combined.size)
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, getOrCreateKey(), GCMParameterSpec(GCM_TAG_BITS, iv))
            String(cipher.doFinal(ciphertext), Charsets.UTF_8)
        } catch (error: MobileException) {
            throw error
        } catch (error: Throwable) {
            throw MobileException.Storage("Failed to decrypt secret '$key': ${error.message ?: error::class.simpleName}")
        }
    }

    override fun setSecret(key: String, value: String) = synchronized(lock) {
        if (key.isBlank()) throw MobileException.Storage("Secret key must not be blank")
        try {
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.ENCRYPT_MODE, getOrCreateKey())
            val iv = cipher.iv
            if (iv == null || iv.size != GCM_IV_BYTES) {
                throw MobileException.Storage("Unexpected AES-GCM IV length for key '$key'")
            }
            val ciphertext = cipher.doFinal(value.toByteArray(Charsets.UTF_8))
            val combined = ByteArray(iv.size + ciphertext.size)
            System.arraycopy(iv, 0, combined, 0, iv.size)
            System.arraycopy(ciphertext, 0, combined, iv.size, ciphertext.size)
            val encoded = Base64.encodeToString(combined, Base64.NO_WRAP)
            if (!prefs.edit().putString(key, encoded).commit()) {
                throw MobileException.Storage("Failed to commit secret '$key' to private preferences")
            }
        } catch (error: MobileException) {
            throw error
        } catch (error: Throwable) {
            throw MobileException.Storage("Failed to encrypt secret '$key': ${error.message ?: error::class.simpleName}")
        }
    }

    override fun deleteSecret(key: String) = synchronized(lock) {
        if (key.isBlank()) throw MobileException.Storage("Secret key must not be blank")
        try {
            if (!prefs.edit().remove(key).commit()) {
                throw MobileException.Storage("Failed to delete secret '$key' from private preferences")
            }
        } catch (error: MobileException) {
            throw error
        } catch (error: Throwable) {
            throw MobileException.Storage("Failed to delete secret '$key': ${error.message ?: error::class.simpleName}")
        }
    }

    companion object {
        private const val KEYSTORE_PROVIDER = "AndroidKeyStore"
        private const val KEY_ALIAS = "dev.akort.mobile.secret_store.v1"
        private const val PREFS_NAME = "dev.akort.secure_secrets"
        private const val TRANSFORMATION = "AES/GCM/NoPadding"
        private const val GCM_IV_BYTES = 12
        private const val GCM_TAG_BITS = 128
    }
}

object AkortPushTokenBridge {
    private val lock = Any()
    private var pendingToken: Pair<String, PushPrivacy>? = null
    private var listener: ((String, PushPrivacy) -> Unit)? = null

    fun onTokenReceived(token: String, privacy: PushPrivacy = PushPrivacy.Generic) {
        val trimmed = token.trim()
        if (trimmed.isEmpty()) return
        val activeListener = synchronized(lock) {
            pendingToken = trimmed to privacy
            listener
        }
        activeListener?.invoke(trimmed, privacy)
    }

    fun attach(onToken: (String, PushPrivacy) -> Unit) {
        val queued = synchronized(lock) {
            listener = onToken
            pendingToken
        }
        queued?.let { (token, privacy) -> onToken(token, privacy) }
    }

    fun detach(onToken: (String, PushPrivacy) -> Unit) {
        synchronized(lock) {
            if (listener === onToken) listener = null
        }
    }
}

data class ThreadMessage(
    val id: String,
    val author: String,
    val roleBadge: String,
    val body: String,
    val timestamp: String,
    val isDecision: Boolean,
    val isError: Boolean,
    val spawnSubtreeNodeId: String? = null,
    val spawnLabel: String? = null,
    val ordinal: Long = 0L,
    val attachments: List<AttachmentRecord> = emptyList(),
    val handoff: HandoffNoticeRecord? = null
)

data class PendingOutboxItem(
    val clientRequestId: String,
    val threadId: String,
    val body: String,
    val createdAtLabel: String,
    val environmentId: String = "env-studio",
    val deviceId: String = "android-local",
    val refusedCode: String? = null,
    val sendError: String? = null
)

data class TreeNodeRow(
    val id: String,
    val parentId: String?,
    val missionId: String,
    val title: String,
    val roleLabel: String,
    val depth: Int,
    val state: AgentState,
    val overlay: ReconnectingOverlay?,
    val foldedCount: Int,
    val hasBlockingDescendant: Boolean,
    val threadId: String,
    val planNodeId: String? = null
)

data class NeedsYouOption(
    val id: String,
    val label: String,
    val isRecommended: Boolean
)

data class NeedsYouItem(
    val requestId: String,
    val project: String,
    val mission: String,
    val agent: String,
    val machine: String,
    val ageLabel: String,
    val isBlocking: Boolean,
    val title: String,
    val evidenceSummary: String,
    val options: List<NeedsYouOption>,
    val desktopOutcome: String? = null,
    val kind: NeedsYouKind = NeedsYouKind.Decision,
    val modelApproval: ModelApprovalDetailRecord? = null,
    val browserOrigin: BrowserOriginDetailRecord? = null
)

data class SovereignMachine(
    val id: String,
    val name: String,
    val transport: EnvironmentTransport,
    val latencyMs: Int,
    val lastContact: String,
    val loadSummary: String,
    val activeRoots: Int,
    val staleInterval: String,
    val isConnected: Boolean,
    val isCurrent: Boolean
)

data class HarnessCapabilityRow(
    val id: String,
    val name: String,
    val statusLabel: String,
    val fields: List<CapabilitySupport>
) {
    companion object {
        val orderedColumns = listOf("Tools", "MCP", "Images", "Plan", "Resume", "Subagents", "Effort", "Cost")
    }
}

data class AccountRecord(
    val id: String,
    val harnessId: String,
    val harnessName: String,
    val label: String,
    val status: AccountLifecycleStatus,
    val activePins: Int,
    val pinGeneration: Long,
    val headroomSummary: String,
    val resetFiveHour: String,
    val resetWeekly: String,
    val sampleAge: String,
    val rolloverNote: String? = null,
    val localSlotsSummary: String? = null
)

data class SetAccountStatusRequest(
    val harnessId: String,
    val accountId: String,
    val status: AccountLifecycleStatus,
    val drainPolicy: AccountDrainPolicy,
    val idempotencyKey: String
)

data class FallbackEntry(
    val id: String,
    val harnessId: String,
    val harnessDisplay: String,
    val model: String,
    val effort: String,
    val poolLabel: String,
    val eligible: Boolean = true,
    val skippedReason: String? = null,
    val executionMode: RouteExecutionMode = RouteExecutionMode.LocalExecution,
    val environmentId: String? = null
)

data class FallbackPolicy(
    val scopeLabel: String,
    val revision: Long,
    val entries: List<FallbackEntry>,
    val onMacroQuota: Boolean,
    val onProviderOutageAfterSecs: Int?,
    val onModelError: Boolean,
    val onOfflineUseLocal: Boolean,
    val failbackPolicy: FailbackPolicy,
    val id: String = "policy-coordinator",
    val scopeKind: String = "role",
    val scopeValue: String = "coordinator",
    val primaryEnvironmentId: String = "env-local",
    val primaryHarnessKey: String = "claude",
    val primaryModelKey: String = "claude-opus",
    val primaryPoolKey: String = "team",
    val primaryEffortKey: String? = "high",
    val primaryExecutionMode: RouteExecutionMode = RouteExecutionMode.LocalExecution
)

enum class RouteExecutionMode(val wireName: String) {
    LocalExecution("LOCAL_EXECUTION"),
    RemoteInference("REMOTE_INFERENCE")
}

enum class ReceiptPhase(val wireName: String) {
    Accepted("ACCEPTED"),
    Completed("COMPLETED"),
    Rejected("REJECTED"),
    Failed("FAILED"),
    PendingOffline("PENDING_OFFLINE")
}

data class ReceiptRecord(
    val clientRequestId: String,
    val phase: ReceiptPhase,
    val revision: Long,
    val resultId: String? = null,
    val issueCode: String? = null
) {
    val isConfirmed: Boolean
        get() = phase == ReceiptPhase.Accepted || phase == ReceiptPhase.Completed || phase == ReceiptPhase.PendingOffline
}

class BridgeReceiptException(val action: String, val receipt: ReceiptRecord) :
    IllegalStateException("$action ${receipt.phase.wireName.lowercase()}${receipt.issueCode?.let { ": $it" } ?: ""}")

const val MAX_MOBILE_ARTIFACT_BYTES: Long = 16L * 1024L * 1024L

const val MAX_RECOVERY_GROUP_SIZE: Int = 100

const val MAX_RECOVERY_OUTCOME_PAGES: Int = 64

private val uuidV7Random = java.security.SecureRandom()

internal fun generateUuidV7(): String {
    val bytes = ByteArray(16)
    uuidV7Random.nextBytes(bytes)
    val millis = System.currentTimeMillis()
    for (i in 0 until 6) bytes[i] = (millis ushr (40 - 8 * i)).toByte()
    bytes[6] = ((bytes[6].toInt() and 0x0f) or 0x70).toByte()
    bytes[8] = ((bytes[8].toInt() and 0x3f) or 0x80).toByte()
    val hex = bytes.joinToString("") { "%02x".format(it.toInt() and 0xff) }
    return "${hex.substring(0, 8)}-${hex.substring(8, 12)}-${hex.substring(12, 16)}-${hex.substring(16, 20)}-${hex.substring(20)}"
}

fun sha256Hex(bytes: ByteArray): String =
    MessageDigest.getInstance("SHA-256").digest(bytes).joinToString("") { "%02x".format(it.toInt() and 0xff) }

enum class AccountSourceKind(val wireName: String) {
    Local("LOCAL"),
    CliProxy("CLI_PROXY"),
    Custom("CUSTOM")
}

enum class AccountRefreshOwner(val wireName: String) {
    LocalHarness("LOCAL_HARNESS"),
    CliProxy("CLI_PROXY"),
    None("NONE")
}

data class QuotaWindowRecord(
    val id: String,
    val accountKey: String,
    val windowKey: String,
    val usedFraction: Double,
    val resetsAtMs: Long? = null,
    val measuredAtMs: Long? = null
)

data class AccountSourceRecord(
    val id: String,
    val revision: Long,
    val kind: AccountSourceKind,
    val harnessKey: String,
    val label: String,
    val priority: Int,
    val enabled: Boolean,
    val baseUrl: String?,
    val secretRef: String?,
    val upstreamIdentity: String,
    val refreshOwner: AccountRefreshOwner,
    val homePath: String?,
    val generation: Long,
    val accountId: String?,
    val accountStatus: AccountLifecycleStatus?,
    val inCooldown: Boolean?,
    val activePins: Long,
    val window5h: QuotaWindowRecord?,
    val window7d: QuotaWindowRecord?,
    val quotas: List<QuotaWindowRecord>
)

data class AccountSourceInput(
    val id: String? = null,
    val revision: Long = 0L,
    val kind: AccountSourceKind,
    val harnessKey: String,
    val label: String,
    val priority: Int = 0,
    val enabled: Boolean = true,
    val baseUrl: String? = null,
    val secretRef: String? = null,
    val upstreamIdentity: String = "",
    val refreshOwner: AccountRefreshOwner,
    val homePath: String? = null,
    val generation: Long = 0L,
    val clientKeyRef: String? = null
)

enum class NeedsYouKind(val wireName: String) {
    ModelApproval("MODEL_APPROVAL"),
    BrowserOrigin("BROWSER_ORIGIN"),
    Decision("DECISION"),
    Approval("APPROVAL"),
    Escalation("ESCALATION"),
    Grant("GRANT"),
    FailedCi("FAILED_CI"),
    Other("OTHER"),
    ActionPrompt("ACTION_PROMPT")
}

enum class ApprovalDecision(val wireName: String) {
    AllowOnce("ALLOW_ONCE"),
    AllowScope("ALLOW_SCOPE"),
    Deny("DENY")
}

data class ModelApprovalBindingRecord(
    val routeSpec: String,
    val selectedModel: String,
    val reasoningEffort: String,
    val accountId: String,
    val accountGeneration: Long,
    val policyRevision: Long,
    val roleKey: String
)

data class ModelApprovalDetailRecord(
    val roleKey: String,
    val primaryModel: String,
    val binding: ModelApprovalBindingRecord
)

data class ModelApprovalPolicyRecord(
    val roleKey: String,
    val modelKey: String,
    val requireOwnerApproval: Boolean,
    val minRemainingQuotaPct: Int? = null,
    val policyRevision: Long = 0L
)

enum class BrowserTabAttachment(val wireName: String) {
    AkortTabGroup("AKORT_TAB_GROUP"),
    UserAttached("USER_ATTACHED")
}

enum class ExternalOriginApproval(val wireName: String) {
    NotRequired("NOT_REQUIRED"),
    Pending("PENDING"),
    Approved("APPROVED"),
    Denied("DENIED")
}

data class BrowserTabBindingRecord(
    val id: String,
    val revision: Long,
    val actorId: String,
    val missionId: String,
    val profileId: String,
    val tabId: String,
    val frameId: String,
    val documentId: String,
    val origin: String,
    val attachment: BrowserTabAttachment,
    val externalOriginApproval: ExternalOriginApproval
)

data class BrowserOriginDetailRecord(
    val binding: BrowserTabBindingRecord?,
    val tool: String,
    val targetOrigin: String,
    val summary: String
)

data class AttachmentRecord(
    val id: String,
    val mediaType: String,
    val byteSize: Long,
    val sha256: String,
    val name: String,
    val width: Int? = null,
    val height: Int? = null,
    val artifactId: String? = null
)

data class ArtifactBytesResult(
    val artifactId: String,
    val sha256: String,
    val totalBytes: Long,
    val bytes: ByteArray
) {
    override fun equals(other: Any?): Boolean {
        if (this === other) return true
        if (other !is ArtifactBytesResult) return false
        return artifactId == other.artifactId &&
            sha256 == other.sha256 &&
            totalBytes == other.totalBytes &&
            bytes.contentEquals(other.bytes)
    }

    override fun hashCode(): Int {
        var result = artifactId.hashCode()
        result = 31 * result + sha256.hashCode()
        result = 31 * result + totalBytes.hashCode()
        result = 31 * result + bytes.contentHashCode()
        return result
    }
}

enum class HandoffReason(val wireName: String) {
    Manual("MANUAL"),
    Quota("QUOTA"),
    Outage("OUTAGE"),
    Failback("FAILBACK")
}

enum class CacheImpact(val wireName: String) {
    Warm("WARM"),
    Partial("PARTIAL"),
    Cold("COLD")
}

enum class ContextPolicy(val wireName: String) {
    Keep("KEEP"),
    Compact("COMPACT"),
    Fresh("FRESH")
}

enum class ApplyTiming(val wireName: String) {
    Immediate("IMMEDIATE"),
    NextTurn("NEXT_TURN")
}

data class RouteTargetRecord(
    val environmentId: String,
    val harnessKey: String,
    val modelKey: String,
    val poolKey: String,
    val effortKey: String? = null,
    val executionMode: RouteExecutionMode = RouteExecutionMode.LocalExecution
)

data class HandoffSummaryStatsRecord(
    val turnsCompacted: Long,
    val tokensBefore: Long,
    val tokensAfter: Long,
    val filesTouched: Long
)

data class HandoffNoticeRecord(
    val fromRoute: RouteTargetRecord,
    val toRoute: RouteTargetRecord,
    val reason: HandoffReason,
    val summaryStats: HandoffSummaryStatsRecord? = null,
    val cacheImpact: CacheImpact? = null,
    val fromAccountKey: String,
    val toAccountKey: String,
    val contextPolicy: ContextPolicy? = null,
    val pinGeneration: Long,
    val artifactId: String? = null
)

data class EntityRefRecord(
    val kind: String,
    val id: String,
    val revision: Long
)

enum class DesignGateState(val wireName: String) {
    Pending("PENDING"),
    Approved("APPROVED"),
    Revise("REVISE"),
    Waived("WAIVED")
}

sealed interface DesignArtifactSource {
    data class Path(val path: String) : DesignArtifactSource
    data class ExternalRef(val externalRef: String) : DesignArtifactSource
    data object Unknown : DesignArtifactSource
}

data class DesignArtifactRecord(
    val id: String,
    val revision: Long,
    val planId: String,
    val nodeId: String,
    val source: DesignArtifactSource,
    val contentDigest: String
)

data class DesignGateRecord(
    val nodeId: String,
    val missionId: String?,
    val state: DesignGateState,
    val artifact: DesignArtifactRecord?,
    val decidedBy: String?,
    val reason: String?,
    val decidedAtMs: Long?,
    val nodeStructuralRevision: Long?
)

data class PlanAdoptionRecord(
    val agentId: String,
    val nodeId: String,
    val adoptedAtSha: String,
    val dirtySnapshotId: String? = null,
    val adoptedAtMs: Long? = null
)

data class LaneInspectionRecord(
    val nodeId: String,
    val missionId: String?,
    val untriagedCount: Long,
    val blockingOpenCount: Long,
    val reviewRounds: Int,
    val verdict: String?,
    val reviewedSha: String?,
    val adoption: PlanAdoptionRecord?,
    val nodeStructuralRevision: Long?
)

enum class ThreadReadGranteeKind(val wireName: String) {
    Principal("PRINCIPAL"),
    Agent("AGENT")
}

data class ThreadReadGrantRecord(
    val id: String,
    val revision: Long,
    val threadId: String,
    val missionId: String,
    val granteeId: String,
    val granteeKind: ThreadReadGranteeKind,
    val grantedBy: String,
    val createdAtMs: Long? = null,
    val revokedAtMs: Long? = null,
    val revokedBy: String? = null
)

data class DelegationEfficiencyRecord(
    val actualTotalTokens: Long,
    val actualInputTokens: Long,
    val actualCachedTokens: Long,
    val actualCostMicros: Long,
    val hasCostData: Boolean,
    val pricedSampleCount: Long,
    val totalSampleCount: Long,
    val allSamplesPriced: Boolean,
    val usagePagesComplete: Boolean,
    val activeAgentCount: Long,
    val estimatedSingleThreadTokens: Long,
    val estimatedSingleThreadCostMicros: Long,
    val inputTokenSavingsPct: Int,
    val plannedLaneCount: Long,
    val plannedReviewedCount: Long,
    val plannedFirstPassCount: Long,
    val plannedFirstPassPct: Int,
    val plannedAvgRoundsTenths: Int,
    val adhocLaneCount: Long,
    val adhocReviewedCount: Long,
    val adhocFirstPassCount: Long,
    val adhocFirstPassPct: Int,
    val adhocAvgRoundsTenths: Int,
    val resolvedSpecDecisions: Long,
    val openSpecDecisions: Long,
    val precodeSpecCatches: Long,
    val deltaReviewSaves: Long,
    val fileLockCollisions: Long
)

data class MissionRoiSummaryRecord(
    val missionId: String,
    val observedCostMicros: Long,
    val coordinatorCostMicros: Long,
    val routingSavingsMicros: Long,
    val contextCounterfactualLowMicros: Long,
    val contextCounterfactualMidMicros: Long,
    val contextCounterfactualHighMicros: Long,
    val compactionsObserved: Long,
    val compactionsAvoided200k: Long,
    val specCatches: Long,
    val specSpendMicros: Long,
    val repoMedianFixRoundMicros: Long? = null,
    val repoFixRoundSampleCount: Long,
    val pairedDeltaReviewSavingsPct: Double? = null,
    val fileLockConflictsPrevented: Long,
    val pairedCostMicros: Long
)

enum class DocKind(val wireName: String) {
    Overview("OVERVIEW"),
    Domain("DOMAIN"),
    Invariant("INVARIANT"),
    Decision("DECISION"),
    Runbook("RUNBOOK"),
    External("EXTERNAL")
}

data class DocMetaRecord(
    val id: String,
    val kind: DocKind,
    val title: String,
    val summary: String,
    val ownsPaths: List<String>,
    val tags: List<String>,
    val lastVerifiedCommit: String,
    val stale: Boolean,
    val staleFiles: List<String>,
    val tokenEstimate: Long,
    val revision: Long,
    val relPath: String
)

data class DocSectionHitRecord(
    val docId: String,
    val relPath: String,
    val heading: String,
    val snippet: String,
    val score: Double,
    val sectionSlug: String,
    val tokenEstimate: Long
)

data class DocTocEntryRecord(
    val heading: String,
    val level: Int,
    val tokenEstimate: Long
)

sealed interface DocContent {
    data class Body(val markdown: String) : DocContent
    data class Toc(val entries: List<DocTocEntryRecord>) : DocContent
}

data class DocReadResultRecord(
    val meta: DocMetaRecord,
    val content: DocContent
)

enum class UpdatePhase(val wireName: String) {
    Idle("IDLE"),
    Checking("CHECKING"),
    Available("AVAILABLE"),
    Staging("STAGING"),
    Staged("STAGED"),
    Draining("DRAINING"),
    Applying("APPLYING"),
    RolledBack("ROLLED_BACK"),
    Failed("FAILED")
}

enum class UpdateApplyTarget(val wireName: String) {
    DesktopOnly("DESKTOP_ONLY"),
    Daemon("DAEMON")
}

enum class UpdateDrainMode(val wireName: String) {
    WaitActiveTurns("WAIT_ACTIVE_TURNS"),
    HibernateNow("HIBERNATE_NOW")
}

enum class UpdateChannel(val wireName: String) {
    Stable("STABLE"),
    Beta("BETA")
}

data class UpdatePolicyRecord(
    val autoCheck: Boolean,
    val autoStage: Boolean,
    val channel: UpdateChannel,
    val drainGraceSecs: Int,
    val manifestUrl: String? = null
)

data class UpdateCandidateRecord(
    val version: String,
    val sourceSha: String,
    val minSchemaVersion: Int,
    val target: String,
    val sha256: String,
    val sizeBytes: Long,
    val changelog: String,
    val url: String
)

data class UpdateProgressRecord(
    val downloadedBytes: Long,
    val totalBytes: Long
)

data class UpdateStatusRecord(
    val currentVersion: String,
    val currentSourceSha: String,
    val phase: UpdatePhase,
    val policy: UpdatePolicyRecord? = null,
    val available: UpdateCandidateRecord? = null,
    val staged: UpdateCandidateRecord? = null,
    val progress: UpdateProgressRecord? = null,
    val lastError: String? = null,
    val lastCheckedAtMs: Long? = null,
    val activeUpdateId: String? = null,
    val pendingTarget: UpdateApplyTarget? = null
)

enum class RouteMode(val wireName: String) {
    Direct("DIRECT"),
    Coordination("COORDINATION"),
    DirectPublic("DIRECT_PUBLIC")
}

enum class RouteKind(val wireName: String) {
    DirectTls("DIRECT_TLS"),
    MeshNoise("MESH_NOISE"),
    Coord("COORD")
}

enum class HostStatus(val wireName: String) {
    Ready("READY"),
    ReconfirmRequired("RECONFIRM_REQUIRED")
}

data class RouteHopRecord(
    val kind: RouteKind,
    val endpoint: String
)

data class HostModesRecord(
    val directEndpoint: String?,
    val coordinationUrl: String?,
    val publicEndpoint: String?,
    val publicAllowedCidrs: List<String>,
    val publicAllowsAnyAddress: Boolean,
    val order: List<RouteMode>,
    val hops: List<RouteHopRecord>
)

data class PairedHostRecord(
    val envId: String,
    val address: String?,
    val deviceId: String,
    val deviceFingerprint: String,
    val originFingerprint: String,
    val spkiFingerprint: String?,
    val scopes: List<String>,
    val pairedAtMs: Long,
    val status: HostStatus,
    val modes: HostModesRecord,
    val retiredIntentCount: Long,
    val retiredIntentsUnreadable: Boolean = false
) {
    val hasRetiredIntents: Boolean get() = retiredIntentsUnreadable || retiredIntentCount > 0L
}

data class PendingPairingRecord(
    val pendingId: String,
    val envId: String,
    val address: String?,
    val deviceId: String,
    val deviceFingerprint: String,
    val originFingerprint: String,
    val spkiFingerprint: String?,
    val grantedScopes: List<String>,
    val offerExpiresAtMs: Long,
    val confirmByMs: Long,
    val originKeyChanged: Boolean,
    val replacesExisting: Boolean
)

interface AkortMobileClient {
    val mode: BackendMode
    fun close() {}
    suspend fun refreshSnapshot() {}
    /** The host of the current session; empty when there is none. */
    fun sessionEnvironmentId(): String
    fun newRequestId(): String
    suspend fun sendMessage(environmentId: String, threadId: String, text: String): ReceiptRecord =
        throw UnsupportedOperationException("sendMessage is not implemented by ${mode::class.simpleName}")
    /** Stores a message in the outbox without waiting for the network; an exception means that it is not stored. */
    suspend fun queueDraft(environmentId: String, threadId: String, text: String, clientRequestId: String)
    /** Sends a stored message; whatever happens here, the outbox or the host has it. */
    suspend fun deliverDraft(environmentId: String, clientRequestId: String): ReceiptRecord
    suspend fun steerAgent(
        agentId: String,
        turnId: String = "",
        method: SteerMethod = SteerMethod.SendNow,
        text: String? = null,
        promoteItemId: String? = null
    ): ReceiptRecord = throw UnsupportedOperationException("steerAgent is not implemented by ${mode::class.simpleName}")
    suspend fun stopAgent(agentId: String, turnId: String = ""): ReceiptRecord =
        throw UnsupportedOperationException("stopAgent is not implemented by ${mode::class.simpleName}")
    suspend fun pauseMission(missionId: String): ReceiptRecord =
        throw UnsupportedOperationException("pauseMission is not implemented by ${mode::class.simpleName}")
    suspend fun resumeMission(missionId: String): ReceiptRecord =
        throw UnsupportedOperationException("resumeMission is not implemented by ${mode::class.simpleName}")
    suspend fun answerRequest(requestId: String, answer: String, optionKey: String? = null): ReceiptRecord
    suspend fun fetchPendingOutbox(): List<PendingOutboxItem> = emptyList()
    suspend fun fetchDesignGates(): List<DesignGateRecord> = emptyList()
    suspend fun fetchPlanAdoptions(): List<PlanAdoptionRecord> = emptyList()
    suspend fun fetchMissionRoiSummaries(): Map<String, MissionRoiSummaryRecord> = emptyMap()
    suspend fun openMissionTree(missionId: String) {}
    suspend fun closeMissionTree(missionId: String) {}
    suspend fun openThreadTranscript(threadId: String) {}
    suspend fun closeThreadTranscript(threadId: String) {}
    suspend fun openThreadQueue(threadId: String) {}
    suspend fun closeThreadQueue(threadId: String) {}
    suspend fun refreshHarnessCapabilities(harnessKey: String): List<CapabilitySupport> = emptyList()
    suspend fun connectHost(envId: String): Boolean = false
    suspend fun fetchSnapshotRecord(): FfiSnapshotRecord? = null
    fun hasActiveSession(): Boolean = true
    fun observeSnapshots(onUpdate: () -> Unit): Long? = null
    fun unsubscribeSnapshots(subscriptionId: Long) {}
    suspend fun fetchMissions(): List<MissionRow>
    suspend fun fetchThreadMessages(threadId: String): List<ThreadMessage>
    suspend fun fetchTreeNodes(missionId: String): List<TreeNodeRow>
    suspend fun fetchNeedsYou(): List<NeedsYouItem>
    suspend fun fetchMachines(): List<SovereignMachine>
    suspend fun fetchCapabilities(): List<HarnessCapabilityRow>
    suspend fun fetchAccounts(): List<AccountRecord>
    suspend fun fetchFallbackPolicy(): FallbackPolicy
    suspend fun fetchRecoveryBatch(): RecoveryBatch?
    suspend fun listRecoveryLeads(recoveryId: String, pageToken: String?): RecoveryLeadPage
    suspend fun resumeAll(recoveryId: String, leadIds: List<String>, idempotencyKey: String): ResumeAllResponse
    suspend fun listRecoveryOutcomes(recoveryId: String, idempotencyKey: String, pageToken: String?): ResumeAllResponse
    suspend fun setAccountStatus(request: SetAccountStatusRequest): AccountRecord?
    suspend fun setFallbackPolicy(policy: FallbackPolicy): FallbackPolicy

    suspend fun refreshAccountSources(): List<AccountSourceRecord> = emptyList()
    suspend fun addAccountSource(input: AccountSourceInput): AccountSourceRecord? = null
    suspend fun updateAccountSource(input: AccountSourceInput): AccountSourceRecord? = null
    suspend fun setAccountSourceEnabled(sourceId: String, enabled: Boolean): AccountSourceRecord? = null
    suspend fun removeAccountSource(sourceId: String): Boolean = false
    suspend fun reorderAccountSources(harnessKey: String, sourceIds: List<String>): List<AccountSourceRecord> = emptyList()

    suspend fun approveModel(requestId: String, binding: ModelApprovalBindingRecord): Boolean = false
    suspend fun denyModel(requestId: String): Boolean = false
    suspend fun fetchModelApprovalPolicy(roleKey: String, modelKey: String): ModelApprovalPolicyRecord? = null
    suspend fun fetchModelApprovalPolicies(): List<ModelApprovalPolicyRecord> = emptyList()
    suspend fun saveModelApprovalPolicy(policy: ModelApprovalPolicyRecord): ModelApprovalPolicyRecord = policy
    suspend fun answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision): Boolean = false
    suspend fun refreshTabBindings(): List<BrowserTabBindingRecord> = emptyList()

    suspend fun fetchArtifact(artifactId: String, expectedSha256: String, maxBytes: Long? = null): Result<ArtifactBytesResult> =
        Result.failure(IllegalStateException("fetchArtifact is not implemented by ${mode::class.simpleName}"))
    suspend fun latestHandoff(threadId: String): HandoffNoticeRecord? = null
    suspend fun switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy): Boolean = false
    suspend fun restartAgent(agentId: String, contextPolicy: ContextPolicy): Boolean = false
    suspend fun failbackAgent(agentId: String, pinGeneration: Long): Boolean = false
    suspend fun handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: Long): Boolean = false

    suspend fun refreshDesignGate(nodeId: String): DesignGateRecord? = null
    suspend fun approveDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, contentDigest: String): Boolean = false
    suspend fun reviseDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, feedback: String): Boolean = false
    suspend fun waiveDesignGate(nodeId: String, reviewedStructuralRevision: Long, reason: String): Boolean = false

    suspend fun adoptAgent(nodeId: String, agentId: String): Boolean = false
    suspend fun inspectLane(nodeId: String): LaneInspectionRecord? = null
    suspend fun refreshThreadReadGrants(): List<ThreadReadGrantRecord> = emptyList()
    suspend fun createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind): Boolean = false
    suspend fun revokeThreadReadGrant(grantId: String): Boolean = false

    suspend fun refreshMissionRoi(missionId: String): MissionRoiSummaryRecord? = null
    suspend fun fetchDelegationEfficiency(): DelegationEfficiencyRecord? = null

    suspend fun refreshDocs(projectId: String, kind: DocKind? = null): List<DocMetaRecord> = emptyList()
    suspend fun searchDocs(projectId: String, query: String, kind: DocKind? = null): List<DocSectionHitRecord> = emptyList()
    suspend fun readDoc(projectId: String, docId: String, tocOnly: Boolean = false, section: String? = null): DocReadResultRecord? = null
    suspend fun refreshStaleDocs(projectId: String): List<DocMetaRecord> = emptyList()

    suspend fun refreshUpdateStatus(): UpdateStatusRecord? = null
    suspend fun checkForUpdate(manifestUrl: String? = null): UpdateStatusRecord? = null
    suspend fun stageUpdate(version: String): UpdateStatusRecord? = null
    suspend fun applyUpdate(version: String, target: UpdateApplyTarget?, drainMode: UpdateDrainMode?, graceSecs: Int?): UpdateStatusRecord? = null
    suspend fun cancelUpdate(version: String? = null): UpdateStatusRecord? = null
    suspend fun saveUpdatePolicy(policy: UpdatePolicyRecord): UpdateStatusRecord? = null

    suspend fun cancelOutboxEntry(clientRequestId: String): Boolean = false
    suspend fun editOutboxEntry(clientRequestId: String, newBody: String): PendingOutboxItem? = null
    suspend fun flushOutbox(): List<PendingOutboxItem> = emptyList()

    suspend fun fetchPairedHosts(): List<PairedHostRecord> = emptyList()
    suspend fun beginPairingQr(qrText: String, address: String): PendingPairingRecord? = null
    suspend fun beginPairingTyped(address: String, code: String): PendingPairingRecord? = null
    suspend fun confirmPairing(pendingId: String): PairedHostRecord? = null
    suspend fun rejectPairing(pendingId: String): Boolean = false
    suspend fun forgetHost(envId: String): Boolean = false
    suspend fun enableCoordination(envId: String, coordinationUrl: String): HostModesRecord? = null
    suspend fun disableCoordination(envId: String): HostModesRecord? = null
    suspend fun enableDirectPublic(envId: String, endpoint: String, allowedCidrs: List<String>, riskAcknowledged: Boolean): HostModesRecord? = null
    suspend fun disableDirectPublic(envId: String): HostModesRecord? = null
    suspend fun setRouteOrder(envId: String, order: List<RouteMode>): HostModesRecord? = null
    suspend fun discardRetiredIntents(envId: String, clientRequestIds: List<String>): Int = 0
    suspend fun fetchRetiredIntents(envId: String): List<PendingOutboxItem> = emptyList()

    suspend fun revokeDevice(deviceId: String): ReceiptRecord =
        throw UnsupportedOperationException("revokeDevice is not implemented by ${mode::class.simpleName}")
    suspend fun registerPushToken(token: String, privacy: PushPrivacy = PushPrivacy.Generic): ReceiptRecord =
        throw UnsupportedOperationException("registerPushToken is not implemented by ${mode::class.simpleName}")
    suspend fun unregisterPushToken(): ReceiptRecord =
        throw UnsupportedOperationException("unregisterPushToken is not implemented by ${mode::class.simpleName}")
    suspend fun suspendSync() {}
    suspend fun resumeSync() {}
    fun isSyncSuspended(): Boolean = false

    suspend fun listTranscriptPage(
        threadId: String,
        pageToken: String? = null,
        afterOrdinal: Long? = null,
        tail: Int? = null,
        maxTokens: Int? = null,
        maxItems: Int? = null
    ): TranscriptPageRecord = TranscriptPageRecord(emptyList(), PageInfo(null, false), truncated = false, nextAfterOrdinal = null)
    suspend fun listMissionsPage(projectId: String? = null, pageToken: String? = null): CursorPage<MissionRow> =
        CursorPage(emptyList(), PageInfo(null, false))
    suspend fun listRequestsPage(missionId: String? = null, pageToken: String? = null): CursorPage<NeedsYouItem> =
        CursorPage(emptyList(), PageInfo(null, false))
    suspend fun listDevicesPage(pageToken: String? = null): CursorPage<MobilePairedDevice> =
        CursorPage(emptyList(), PageInfo(null, false))
    suspend fun listMarkersPage(threadId: String, pageToken: String? = null): CursorPage<MobileMarker> =
        CursorPage(emptyList(), PageInfo(null, false))

    suspend fun docsForFiles(projectId: String, paths: List<String>): DocsForFilesRecord =
        DocsForFilesRecord(emptyList(), truncated = false)
    suspend fun markDocVerified(projectId: String, docId: String, commit: String): Boolean = false
    suspend fun upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: Long): ReceiptRecord =
        throw UnsupportedOperationException("upsertDoc is not implemented by ${mode::class.simpleName}")
    suspend fun rebuildDocsIndex(projectId: String): Boolean = false
}

class ShadowAkortMobileClient(override val mode: BackendMode = BackendMode.Shadow) : AkortMobileClient {
    private val pendingOutbox = mutableListOf<PendingOutboxItem>()
    private val queuedMessagesByThread = mutableMapOf<String, MutableList<ThreadMessage>>()
    private val resolvedRequestIds = mutableSetOf<String>()
    private val stoppedAgentIds = mutableSetOf<String>()
    private val pausedMissionIds = mutableSetOf<String>()
    private var syncSuspended = false
    private var registeredPushToken: String? = null
    private var isOffline = false
    private var receiptRevision = 0L
    private var currentEnvironmentId = "env-studio"

    private val shadowDevices = mutableListOf(
        MobilePairedDevice(
            id = "android-local",
            revision = 1uL,
            label = "Akort Android (Shadow)",
            principalId = "principal-android",
            platformKey = "android",
            pairedAtMs = 1_734_000_000_000L,
            lastSeenMs = 1_734_100_000_000L,
            revoked = false
        )
    )

    private val artifactBytes: Map<String, ByteArray> by lazy {
        mapOf(
            "artifact-replay-01" to shadowArtifactBytes(184_320),
            "artifact-frame-log-02" to shadowArtifactBytes(4_096)
        )
    }

    private val artifactDigests: Map<String, String> by lazy { artifactBytes.mapValues { sha256Hex(it.value) } }

    private fun shadowArtifactBytes(size: Int): ByteArray = ByteArray(size) { idx -> (idx * 3 + 7).toByte() }

    fun setOffline(offline: Boolean) {
        isOffline = offline
    }

    fun answerLocally(requestId: String, answer: String, optionKey: String?): ReceiptRecord {
        val clientRequestId = UUID.randomUUID().toString()
        if (isOffline) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "OFFLINE_ACTION_FORBIDDEN")
        val item = needsYouFixture().firstOrNull { it.requestId == requestId && it.requestId !in resolvedRequestIds }
            ?: return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "NOT_FOUND")
        if (item.desktopOutcome != null) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "ALREADY_RESOLVED")
        if (optionKey != null && item.options.none { it.id == optionKey }) {
            return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "UNKNOWN_OPTION")
        }
        if (optionKey == null && answer.isBlank()) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "EMPTY_ANSWER")
        receiptRevision += 1L
        resolvedRequestIds.add(requestId)
        return ReceiptRecord(clientRequestId, ReceiptPhase.Completed, receiptRevision, resultId = requestId)
    }

    override fun sessionEnvironmentId(): String = currentEnvironmentId

    override fun newRequestId(): String = UUID.randomUUID().toString()

    override suspend fun sendMessage(environmentId: String, threadId: String, text: String): ReceiptRecord {
        val trimmed = text.trim()
        val clientRequestId = UUID.randomUUID().toString()
        if (isOffline) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "OFFLINE_ACTION_FORBIDDEN")
        if (trimmed.isEmpty()) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "EMPTY_MESSAGE")
        receiptRevision += 1L
        val queued = queuedMessagesByThread.getOrPut(threadId) { mutableListOf() }
        queued.add(
            ThreadMessage(
                id = clientRequestId,
                author = "You",
                roleBadge = "Sent",
                body = trimmed,
                timestamp = "Now",
                isDecision = false,
                isError = false,
                ordinal = 100L + queued.size
            )
        )
        return ReceiptRecord(clientRequestId, ReceiptPhase.Completed, receiptRevision, resultId = clientRequestId)
    }

    override suspend fun queueDraft(environmentId: String, threadId: String, text: String, clientRequestId: String) {
        val isKnown = fetchMissions().any { mission ->
            mission.rootThreadId == threadId || fetchTreeNodes(mission.id).any { it.threadId == threadId }
        }
        check(isKnown) { "The mission of thread $threadId is not loaded, so the message was not queued. Refresh and try again." }
        check(environmentId == currentEnvironmentId) { "The message was written for host $environmentId, but $currentEnvironmentId is connected" }
        val trimmed = text.trim()
        require(trimmed.isNotEmpty()) { "A message must not be empty" }
        pendingOutbox.add(
            PendingOutboxItem(
                clientRequestId = clientRequestId,
                threadId = threadId,
                body = trimmed,
                createdAtLabel = "Pending on this device",
                environmentId = currentEnvironmentId
            )
        )
    }

    override suspend fun deliverDraft(environmentId: String, clientRequestId: String): ReceiptRecord {
        check(environmentId == currentEnvironmentId) { "The message waits in the outbox of host $environmentId, because $currentEnvironmentId is connected" }
        receiptRevision += 1L
        if (isOffline) return ReceiptRecord(clientRequestId, ReceiptPhase.PendingOffline, receiptRevision)
        val draft = pendingOutbox.firstOrNull { it.clientRequestId == clientRequestId }
            ?: throw IllegalStateException("Message $clientRequestId was discarded before it was sent")
        pendingOutbox.remove(draft)
        val queued = queuedMessagesByThread.getOrPut(draft.threadId) { mutableListOf() }
        queued.add(
            ThreadMessage(
                id = clientRequestId,
                author = "You",
                roleBadge = "Queued",
                body = draft.body,
                timestamp = "Now",
                isDecision = false,
                isError = false,
                ordinal = 100L + queued.size
            )
        )
        return ReceiptRecord(clientRequestId, ReceiptPhase.Accepted, receiptRevision, resultId = clientRequestId)
    }

    override suspend fun steerAgent(
        agentId: String,
        turnId: String,
        method: SteerMethod,
        text: String?,
        promoteItemId: String?
    ): ReceiptRecord {
        val clientRequestId = UUID.randomUUID().toString()
        if (isOffline) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "OFFLINE_ACTION_FORBIDDEN")
        if (agentId.isBlank()) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "INVALID_AGENT")
        receiptRevision += 1L
        stoppedAgentIds.remove(agentId)
        val trimmed = text?.trim().orEmpty()
        if (trimmed.isNotEmpty()) {
            val threadId = fetchTreeNodes("mission-atlas").firstOrNull { it.id == agentId }?.threadId ?: "thread-atlas-root"
            val queued = queuedMessagesByThread.getOrPut(threadId) { mutableListOf() }
            queued.add(
                ThreadMessage(
                    id = clientRequestId,
                    author = "You",
                    roleBadge = "Steer",
                    body = trimmed,
                    timestamp = "Now",
                    isDecision = false,
                    isError = false,
                    ordinal = 100L + queued.size
                )
            )
        }
        return ReceiptRecord(clientRequestId, ReceiptPhase.Completed, receiptRevision, resultId = agentId)
    }

    override suspend fun stopAgent(agentId: String, turnId: String): ReceiptRecord {
        val clientRequestId = UUID.randomUUID().toString()
        if (isOffline) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "OFFLINE_ACTION_FORBIDDEN")
        if (agentId.isBlank()) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "INVALID_AGENT")
        receiptRevision += 1L
        stoppedAgentIds.add(agentId)
        return ReceiptRecord(clientRequestId, ReceiptPhase.Completed, receiptRevision, resultId = agentId)
    }

    override suspend fun pauseMission(missionId: String): ReceiptRecord {
        val clientRequestId = UUID.randomUUID().toString()
        if (isOffline) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "OFFLINE_ACTION_FORBIDDEN")
        if (missionId.isBlank()) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "INVALID_MISSION")
        receiptRevision += 1L
        pausedMissionIds.add(missionId)
        return ReceiptRecord(clientRequestId, ReceiptPhase.Completed, receiptRevision, resultId = missionId)
    }

    override suspend fun resumeMission(missionId: String): ReceiptRecord {
        val clientRequestId = UUID.randomUUID().toString()
        if (isOffline) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "OFFLINE_ACTION_FORBIDDEN")
        if (missionId.isBlank()) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "INVALID_MISSION")
        receiptRevision += 1L
        pausedMissionIds.remove(missionId)
        return ReceiptRecord(clientRequestId, ReceiptPhase.Completed, receiptRevision, resultId = missionId)
    }

    override suspend fun answerRequest(requestId: String, answer: String, optionKey: String?): ReceiptRecord =
        answerLocally(requestId, answer, optionKey)

    override suspend fun refreshSnapshot() {}

    override suspend fun fetchPendingOutbox(): List<PendingOutboxItem> = pendingOutbox.toList()

    override suspend fun fetchDesignGates(): List<DesignGateRecord> = designGates.toList()

    override suspend fun fetchPlanAdoptions(): List<PlanAdoptionRecord> = planAdoptions.toList()

    override suspend fun fetchMissionRoiSummaries(): Map<String, MissionRoiSummaryRecord> = missionRoiSummaries.toMap()

    override suspend fun openMissionTree(missionId: String) {}

    override suspend fun closeMissionTree(missionId: String) {}

    override suspend fun openThreadTranscript(threadId: String) {}

    override suspend fun closeThreadTranscript(threadId: String) {}

    override suspend fun openThreadQueue(threadId: String) {}

    override suspend fun closeThreadQueue(threadId: String) {}

    override suspend fun refreshHarnessCapabilities(harnessKey: String): List<CapabilitySupport> =
        fetchCapabilities().firstOrNull { it.id == harnessKey }?.fields.orEmpty()

    override suspend fun fetchSnapshotRecord(): FfiSnapshotRecord? = null

    override fun hasActiveSession(): Boolean = true

    override fun observeSnapshots(onUpdate: () -> Unit): Long? = null

    override fun unsubscribeSnapshots(subscriptionId: Long) {}

    override suspend fun connectHost(envId: String): Boolean {
        if (pairedHosts.none { it.envId == envId }) return false
        currentEnvironmentId = envId
        return true
    }

    private var batch = RecoveryBatch(
        recoveryId = "rec-atlas-01",
        revision = 4L,
        createdAtMs = 1_734_100_000_000L,
        totalLeads = 3,
        unresolvedCount = 3
    )

    private var leads = mutableListOf(
        RecoveryLeadEntry("lead-01", "Location stream", "Atlas", unresolved = true, eligible = true),
        RecoveryLeadEntry("lead-02", "Map view", "Atlas", unresolved = true, eligible = true),
        RecoveryLeadEntry("lead-03", "CI triage #92", "Beacon", unresolved = true, eligible = true)
    )

    private val outcomesByKey = mutableMapOf<String, List<RecoveryLeadOutcome>>()

    private var accountSources = mutableListOf(
        AccountSourceRecord(
            id = "src-claude-team",
            revision = 3L,
            kind = AccountSourceKind.CliProxy,
            harnessKey = "claude",
            label = "Claude Team",
            priority = 0,
            enabled = true,
            baseUrl = "https://api.anthropic.example",
            secretRef = "keychain:claude-team",
            upstreamIdentity = "team@akort.dev",
            refreshOwner = AccountRefreshOwner.CliProxy,
            homePath = null,
            generation = 5L,
            accountId = "acct-claude-team",
            accountStatus = AccountLifecycleStatus.Active,
            inCooldown = false,
            activePins = 4L,
            window5h = QuotaWindowRecord("qw-5h-claude", "acct-claude-team", "5h", 0.22, 1_734_112_000_000L, 1_734_100_000_000L),
            window7d = QuotaWindowRecord("qw-7d-claude", "acct-claude-team", "7d", 0.48, 1_734_400_000_000L, 1_734_100_000_000L),
            quotas = listOf(
                QuotaWindowRecord("qw-5h-claude", "acct-claude-team", "5h", 0.22, 1_734_112_000_000L, 1_734_100_000_000L),
                QuotaWindowRecord("qw-7d-claude", "acct-claude-team", "7d", 0.48, 1_734_400_000_000L, 1_734_100_000_000L)
            )
        ),
        AccountSourceRecord(
            id = "src-codex-north",
            revision = 2L,
            kind = AccountSourceKind.CliProxy,
            harnessKey = "codex",
            label = "Codex North",
            priority = 0,
            enabled = true,
            baseUrl = "https://api.openai.example",
            secretRef = "keychain:codex-north",
            upstreamIdentity = "north@akort.dev",
            refreshOwner = AccountRefreshOwner.CliProxy,
            homePath = "~/.codex",
            generation = 8L,
            accountId = "acct-codex-north",
            accountStatus = AccountLifecycleStatus.Active,
            inCooldown = false,
            activePins = 2L,
            window5h = QuotaWindowRecord("qw-5h-codex", "acct-codex-north", "5h", 0.36, 1_734_103_000_000L, 1_734_099_000_000L),
            window7d = QuotaWindowRecord("qw-7d-codex", "acct-codex-north", "7d", 0.71, 1_734_500_000_000L, 1_734_099_000_000L),
            quotas = listOf(
                QuotaWindowRecord("qw-5h-codex", "acct-codex-north", "5h", 0.36, 1_734_103_000_000L, 1_734_099_000_000L),
                QuotaWindowRecord("qw-7d-codex", "acct-codex-north", "7d", 0.71, 1_734_500_000_000L, 1_734_099_000_000L)
            )
        ),
        AccountSourceRecord(
            id = "src-local-vllm",
            revision = 1L,
            kind = AccountSourceKind.Local,
            harnessKey = "local-v1",
            label = "Local /v1 (vLLM · Studio)",
            priority = 1,
            enabled = true,
            baseUrl = "http://127.0.0.1:8080/v1",
            secretRef = null,
            upstreamIdentity = "studio-gpu",
            refreshOwner = AccountRefreshOwner.LocalHarness,
            homePath = "/models/qwen4",
            generation = 4L,
            accountId = "acct-local-vllm",
            accountStatus = AccountLifecycleStatus.Active,
            inCooldown = null,
            activePins = 1L,
            window5h = null,
            window7d = null,
            quotas = emptyList()
        ),
        AccountSourceRecord(
            id = "src-opencode-studio",
            revision = 1L,
            kind = AccountSourceKind.Custom,
            harnessKey = "opencode",
            label = "OpenCode Studio",
            priority = 0,
            enabled = true,
            baseUrl = null,
            secretRef = "keychain:opencode-studio",
            upstreamIdentity = "studio@akort.dev",
            refreshOwner = AccountRefreshOwner.CliProxy,
            homePath = "~/.opencode",
            generation = 3L,
            accountId = "acct-opencode-studio",
            accountStatus = AccountLifecycleStatus.Cooldown,
            inCooldown = true,
            activePins = 1L,
            window5h = QuotaWindowRecord("qw-5h-opencode", "acct-opencode-studio", "5h", 0.95, 1_734_105_000_000L, 1_734_100_000_000L),
            window7d = QuotaWindowRecord("qw-7d-opencode", "acct-opencode-studio", "7d", 0.41, 1_734_600_000_000L, 1_734_100_000_000L),
            quotas = listOf(
                QuotaWindowRecord("qw-5h-opencode", "acct-opencode-studio", "5h", 0.95, 1_734_105_000_000L, 1_734_100_000_000L),
                QuotaWindowRecord("qw-7d-opencode", "acct-opencode-studio", "7d", 0.41, 1_734_600_000_000L, 1_734_100_000_000L)
            )
        )
    )

    private val modelApprovalPolicies = mutableListOf(
        ModelApprovalPolicyRecord(
            roleKey = "coordinator",
            modelKey = "claude-opus-4.1",
            requireOwnerApproval = true,
            minRemainingQuotaPct = 25,
            policyRevision = 2L
        ),
        ModelApprovalPolicyRecord(
            roleKey = "worker",
            modelKey = "codex-gpt-5",
            requireOwnerApproval = false,
            minRemainingQuotaPct = null,
            policyRevision = 1L
        )
    )

    private val tabBindings = mutableListOf(
        BrowserTabBindingRecord(
            id = "tab-bind-atlas-01",
            revision = 3L,
            actorId = "agent-map-view",
            missionId = "mission-atlas",
            profileId = "profile-studio",
            tabId = "tab-courier-docs",
            frameId = "frame-main",
            documentId = "doc-courier-map",
            origin = "https://maps.courier.example",
            attachment = BrowserTabAttachment.AkortTabGroup,
            externalOriginApproval = ExternalOriginApproval.Pending
        ),
        BrowserTabBindingRecord(
            id = "tab-bind-beacon-01",
            revision = 1L,
            actorId = "agent-ci",
            missionId = "mission-beacon",
            profileId = "profile-studio",
            tabId = "tab-release-notes",
            frameId = "frame-main",
            documentId = "doc-ci-dashboard",
            origin = "https://ci.beacon.example",
            attachment = BrowserTabAttachment.UserAttached,
            externalOriginApproval = ExternalOriginApproval.Approved
        )
    )

    private var designGates = mutableListOf(
        DesignGateRecord(
            nodeId = "node-root",
            missionId = "mission-atlas",
            state = DesignGateState.Approved,
            artifact = DesignArtifactRecord(
                id = "design-art-atlas-01",
                revision = 2L,
                planId = "plan-atlas-01",
                nodeId = "node-root",
                source = DesignArtifactSource.Path("designs/atlas/refresh-interval.md"),
                contentDigest = "sha256:7f4c2a91"
            ),
            decidedBy = "Owner",
            reason = "Approved refresh cadence layout",
            decidedAtMs = 1_734_099_000_000L,
            nodeStructuralRevision = 4L
        ),
        DesignGateRecord(
            nodeId = "node-map",
            missionId = "mission-atlas",
            state = DesignGateState.Pending,
            artifact = DesignArtifactRecord(
                id = "design-art-artifact-02",
                revision = 1L,
                planId = "plan-atlas-01",
                nodeId = "node-map",
                source = DesignArtifactSource.ExternalRef("figma://atlas/map-view"),
                contentDigest = "sha256:1b8d3e40"
            ),
            decidedBy = null,
            reason = null,
            decidedAtMs = null,
            nodeStructuralRevision = 3L
        ),
        DesignGateRecord(
            nodeId = "node-cluster",
            missionId = "mission-atlas",
            state = DesignGateState.Pending,
            artifact = null,
            decidedBy = null,
            reason = null,
            decidedAtMs = null,
            nodeStructuralRevision = null
        )
    )

    private val designArtifacts = designGates.mapNotNull { it.artifact }.toMutableList()

    private val planAdoptions = mutableListOf(
        PlanAdoptionRecord(
            agentId = "agent-location",
            nodeId = "node-location",
            adoptedAtSha = "9f2a4c1",
            dirtySnapshotId = null,
            adoptedAtMs = 1_734_098_500_000L
        )
    )

    private val threadReadGrants = mutableListOf(
        ThreadReadGrantRecord(
            id = "grant-thread-01",
            revision = 1L,
            threadId = "thread-atlas-root",
            missionId = "mission-atlas",
            granteeId = "agent-map-view",
            granteeKind = ThreadReadGranteeKind.Agent,
            grantedBy = "Owner",
            createdAtMs = 1_734_097_000_000L,
            revokedAtMs = null,
            revokedBy = null
        )
    )

    private var delegationEfficiency: DelegationEfficiencyRecord? = DelegationEfficiencyRecord(
        actualTotalTokens = 184_400L,
        actualInputTokens = 121_800L,
        actualCachedTokens = 42_100L,
        actualCostMicros = 2_950_000L,
        hasCostData = true,
        pricedSampleCount = 14L,
        totalSampleCount = 14L,
        allSamplesPriced = true,
        usagePagesComplete = true,
        activeAgentCount = 4L,
        estimatedSingleThreadTokens = 268_000L,
        estimatedSingleThreadCostMicros = 4_120_000L,
        inputTokenSavingsPct = 31,
        plannedLaneCount = 3L,
        plannedReviewedCount = 3L,
        plannedFirstPassCount = 2L,
        plannedFirstPassPct = 67,
        plannedAvgRoundsTenths = 13,
        adhocLaneCount = 1L,
        adhocReviewedCount = 1L,
        adhocFirstPassCount = 0L,
        adhocFirstPassPct = 0,
        adhocAvgRoundsTenths = 20,
        resolvedSpecDecisions = 5L,
        openSpecDecisions = 1L,
        precodeSpecCatches = 2L,
        deltaReviewSaves = 1L,
        fileLockCollisions = 0L
    )

    private val missionRoiSummaries = mutableMapOf(
        "mission-atlas" to MissionRoiSummaryRecord(
            missionId = "mission-atlas",
            observedCostMicros = 2_950_000L,
            coordinatorCostMicros = 720_000L,
            routingSavingsMicros = 1_170_000L,
            contextCounterfactualLowMicros = 3_400_000L,
            contextCounterfactualMidMicros = 3_900_000L,
            contextCounterfactualHighMicros = 4_600_000L,
            compactionsObserved = 1L,
            compactionsAvoided200k = 2L,
            specCatches = 2L,
            specSpendMicros = 180_000L,
            repoMedianFixRoundMicros = 410_000L,
            repoFixRoundSampleCount = 6L,
            pairedDeltaReviewSavingsPct = 18.5,
            fileLockConflictsPrevented = 1L,
            pairedCostMicros = 410_000L
        )
    )

    private val docsIndexCatalog = mutableListOf(
        DocMetaRecord(
            id = "doc-bridge-overview",
            kind = DocKind.Overview,
            title = "Android bridge overview",
            summary = "How the Android bridge projects snapshots and actions.",
            ownsPaths = listOf("apps/mobile-android/"),
            tags = listOf("mobile", "android", "bridge"),
            lastVerifiedCommit = "a3c9f21",
            stale = false,
            staleFiles = emptyList(),
            tokenEstimate = 420L,
            revision = 2L,
            relPath = "docs/internals/android-bridge.md"
        ),
        DocMetaRecord(
            id = "doc-artifact-caps",
            kind = DocKind.Invariant,
            title = "Artifact byte caps",
            summary = "Artifacts are metadata-first and fetched on demand under 16 MiB.",
            ownsPaths = listOf("apps/mobile-android/app/src/main/java/dev/akort/bridge/"),
            tags = listOf("artifacts", "invariants"),
            lastVerifiedCommit = "b7e1d04",
            stale = true,
            staleFiles = listOf("apps/mobile-android/app/src/main/java/dev/akort/bridge/AkortBridge.kt"),
            tokenEstimate = 310L,
            revision = 3L,
            relPath = "docs/internals/artifacts.md"
        ),
        DocMetaRecord(
            id = "doc-update-runbook",
            kind = DocKind.Runbook,
            title = "Update rollout runbook",
            summary = "Staging, draining, and rollback steps for mobile updates.",
            ownsPaths = listOf("apps/mobile-android/"),
            tags = listOf("updates", "runbook"),
            lastVerifiedCommit = "c1f44a8",
            stale = false,
            staleFiles = emptyList(),
            tokenEstimate = 280L,
            revision = 1L,
            relPath = "docs/operations/mobile-updates.md"
        )
    )

    private var updateStatus = UpdateStatusRecord(
        currentVersion = "1.0.0",
        currentSourceSha = "a3c9f21",
        phase = UpdatePhase.Idle,
        policy = UpdatePolicyRecord(
            autoCheck = true,
            autoStage = false,
            channel = UpdateChannel.Stable,
            drainGraceSecs = 90,
            manifestUrl = "https://updates.akort.example/stable.json"
        )
    )

    private val retiredIntentsByEnv: MutableMap<String, MutableList<PendingOutboxItem>> = mutableMapOf(
        "env-north" to mutableListOf(
            PendingOutboxItem(
                clientRequestId = "retired-north-01",
                threadId = "thread-north-root",
                body = "Retry the release pipeline check after re-pairing",
                createdAtLabel = "Queued 09:14",
                environmentId = "env-north",
                deviceId = "android-prev"
            ),
            PendingOutboxItem(
                clientRequestId = "retired-north-02",
                threadId = "thread-north-ci",
                body = "Re-run integration smoke on the previous pairing",
                createdAtLabel = "Queued 09:22",
                environmentId = "env-north",
                deviceId = "android-prev"
            )
        )
    )

    private var pairedHosts = mutableListOf(
        PairedHostRecord(
            envId = "env-studio",
            address = "studio-mbp.local:443",
            deviceId = "android-local",
            deviceFingerprint = "fp-device-studio",
            originFingerprint = "fp-origin-studio",
            spkiFingerprint = "spki-studio",
            scopes = listOf("read", "write", "outbox"),
            pairedAtMs = 1_734_000_000_000L,
            status = HostStatus.Ready,
            modes = HostModesRecord(
                directEndpoint = "studio-mbp.local:443",
                coordinationUrl = null,
                publicEndpoint = null,
                publicAllowedCidrs = emptyList(),
                publicAllowsAnyAddress = false,
                order = listOf(RouteMode.Direct),
                hops = listOf(RouteHopRecord(RouteKind.DirectTls, "studio-mbp.local:443"))
            ),
            retiredIntentCount = 0L
        ),
        PairedHostRecord(
            envId = "env-north",
            address = null,
            deviceId = "android-local",
            deviceFingerprint = "fp-device-north",
            originFingerprint = "fp-origin-north",
            spkiFingerprint = null,
            scopes = listOf("read", "write"),
            pairedAtMs = 1_733_900_000_000L,
            status = HostStatus.Ready,
            modes = HostModesRecord(
                directEndpoint = null,
                coordinationUrl = "https://coord.akort.example",
                publicEndpoint = null,
                publicAllowedCidrs = emptyList(),
                publicAllowsAnyAddress = false,
                order = listOf(RouteMode.Coordination),
                hops = listOf(RouteHopRecord(RouteKind.Coord, "https://coord.akort.example"))
            ),
            retiredIntentCount = 2L
        )
    )

    private var pendingPairing: PendingPairingRecord? = null

    private var accounts = mutableListOf(
        AccountRecord("acct-claude-team", "claude", "Claude", "Team", AccountLifecycleStatus.Active, 4, 12L, "78% headroom", "5h reset 2h 14m", "Weekly reset Thu 09:00", "14s ago"),
        AccountRecord("acct-codex-north", "codex", "Codex", "North", AccountLifecycleStatus.Active, 2, 8L, "64% headroom", "5h reset 48m", "Weekly reset Sun 00:00", "9s ago", rolloverNote = "10:42 Codex Studio → North · macro quota"),
        AccountRecord("acct-ag-main", "antigravity", "Antigravity", "Main", AccountLifecycleStatus.Active, 1, 5L, "91% headroom", "5h reset 4h 05m", "Weekly reset Mon 00:00", "22s ago"),
        AccountRecord("acct-opencode-studio", "opencode", "OpenCode", "Studio", AccountLifecycleStatus.Cooldown, 1, 3L, "Burst 429 · retry 38s", "5h reset 1h 12m", "Weekly reset Fri 18:00", "5s ago"),
        AccountRecord("acct-custom-acp", "custom-acp", "Custom ACP", "Internal Runner", AccountLifecycleStatus.Disabled, 0, 1L, "Permission review required", "Telemetry unknown", "Telemetry unknown", "4m ago"),
        AccountRecord("acct-local-vllm", "local-v1", "Local /v1 (vLLM · Studio)", "Studio GPU", AccountLifecycleStatus.Active, 1, 4L, "Qwen4-35B-A3B", "Prefix cache 3m", "Local endpoint reachable", "3s ago", localSlotsSummary = "Slots 2/4 · prefix cache 3m")
    )

    private var fallbackPolicy = FallbackPolicy(
        scopeLabel = "Role · Coordinator",
        revision = 7L,
        entries = listOf(
            FallbackEntry("fb-1", "claude", "Claude", "Claude Opus", "high", "Team"),
            FallbackEntry("fb-2", "codex", "Codex", "Codex GPT-5", "high", "North"),
            FallbackEntry("fb-3", "antigravity", "Antigravity", "Antigravity Neon", "medium", "Main"),
            FallbackEntry("fb-4", "local-v1", "Local /v1 (vLLM · Studio)", "Qwen4-35B-A3B", "default", "Studio GPU")
        ),
        onMacroQuota = true,
        onProviderOutageAfterSecs = 90,
        onModelError = true,
        onOfflineUseLocal = true,
        failbackPolicy = FailbackPolicy.NewAgentsImmediately
    )

    override suspend fun fetchMissions(): List<MissionRow> = listOf(
        MissionRow(
            "mission-atlas",
            "Atlas",
            "Live courier tracking",
            "studio-mbp · LAN",
            if ("mission-atlas" in pausedMissionIds) AgentState.Stopped else AgentState.Running,
            ReconnectingOverlay(2, 18),
            6,
            "14s",
            "thread-atlas-root",
            rootAgentId = "node-root",
            pausePhase = if ("mission-atlas" in pausedMissionIds) "Paused" else "Live"
        ),
        MissionRow(
            "mission-beacon",
            "Beacon",
            "Release pipeline #92",
            "north-box · Tailscale",
            if ("mission-beacon" in pausedMissionIds) AgentState.Stopped else AgentState.NeedsYou,
            null,
            3,
            "2m",
            "thread-beacon-root",
            rootAgentId = "node-root",
            pausePhase = if ("mission-beacon" in pausedMissionIds) "Paused" else "Live"
        ),
        MissionRow(
            "mission-cedar",
            "Cedar",
            "Schema migration audit",
            "studio-mbp · LAN",
            if ("mission-cedar" in pausedMissionIds) AgentState.Stopped else AgentState.Waiting,
            null,
            2,
            "9m",
            "thread-cedar-root",
            rootAgentId = "node-root",
            pausePhase = if ("mission-cedar" in pausedMissionIds) "Paused" else "Live"
        )
    )

    private val sampleHandoff = HandoffNoticeRecord(
        fromRoute = RouteTargetRecord("env-studio", "claude", "claude-opus-4.1", "team", "high"),
        toRoute = RouteTargetRecord("env-north", "codex", "codex-gpt-5", "north", "high"),
        reason = HandoffReason.Quota,
        summaryStats = HandoffSummaryStatsRecord(4, 48_000, 21_000, 3),
        cacheImpact = CacheImpact.Partial,
        fromAccountKey = "acct-claude-team",
        toAccountKey = "acct-codex-north",
        contextPolicy = ContextPolicy.Compact,
        pinGeneration = 13L,
        artifactId = "artifact-handoff-01"
    )

    override suspend fun fetchThreadMessages(threadId: String): List<ThreadMessage> =
        threadFixture() + queuedMessagesByThread[threadId].orEmpty()

    private fun threadFixture(): List<ThreadMessage> = listOf(
        ThreadMessage("msg-1", "Coordinator", "Root", "Split live courier tracking into Location stream ingestion and Map view rendering. Waiting on refresh cadence decision.", "10:39", isDecision = true, isError = false, spawnSubtreeNodeId = "node-location", spawnLabel = "Location stream · 2 children", ordinal = 1L),
        ThreadMessage("msg-2", "Map view", "Worker", "Provider probe returned 503 during tile diff check. Session and account pin preserved while reconnecting.", "10:42", isDecision = false, isError = true, ordinal = 2L),
        ThreadMessage("msg-3", "Location stream", "Lead", "WebSocket frame parser verified against replay fixtures. Ready to wire 2s or 5s refresh interval once answered.", "10:44", isDecision = false, isError = false, ordinal = 3L),
        ThreadMessage(
            id = "msg-4",
            author = "Coordinator",
            roleBadge = "Root",
            body = "Compacted context and handed the lane to Codex North while keeping the active pin generation.",
            timestamp = "10:47",
            isDecision = false,
            isError = false,
            ordinal = 4L,
            attachments = listOf(
                AttachmentRecord(
                    id = "att-replay-01",
                    mediaType = "image/png",
                    byteSize = artifactBytes.getValue("artifact-replay-01").size.toLong(),
                    sha256 = artifactDigests.getValue("artifact-replay-01"),
                    name = "replay-diff.png",
                    width = 1280,
                    height = 720,
                    artifactId = "artifact-replay-01"
                ),
                AttachmentRecord(
                    id = "att-frame-log-02",
                    mediaType = "text/plain",
                    byteSize = artifactBytes.getValue("artifact-frame-log-02").size.toLong(),
                    sha256 = artifactDigests.getValue("artifact-frame-log-02"),
                    name = "frame-sample.log",
                    artifactId = "artifact-frame-log-02"
                )
            ),
            handoff = sampleHandoff
        )
    )

    override suspend fun fetchTreeNodes(missionId: String): List<TreeNodeRow> = listOf(
        TreeNodeRow("node-root", null, missionId, "Atlas Coordinator", "Root", 0, AgentState.Running, null, 0, true, "thread-atlas-root", planNodeId = "node-root"),
        TreeNodeRow("node-location", "node-root", missionId, "Location stream", "Lead", 1, AgentState.Running, null, 0, false, "thread-location", planNodeId = "node-location"),
        TreeNodeRow("node-socket", "node-location", missionId, "Courier frame parser", "Worker", 2, AgentState.Done, null, 0, false, "thread-socket"),
        TreeNodeRow("node-map", "node-location", missionId, "Map view", "Worker", 2, AgentState.Waiting, ReconnectingOverlay(2, 18), 0, true, "thread-map", planNodeId = "node-map"),
        TreeNodeRow("node-cluster", "node-map", missionId, "Pin clustering pass", "Worker", 3, AgentState.NeedsYou, null, 0, false, "thread-cluster", planNodeId = "node-cluster"),
        TreeNodeRow("node-tile-cache", "node-cluster", missionId, "Viewport tile cache", "Worker", 4, AgentState.Queued, null, 118, false, "thread-tile-cache"),
        TreeNodeRow("node-deep-verify", "node-tile-cache", missionId, "Offline replay check", "Verifier", 5, AgentState.Running, null, 0, false, "thread-deep-verify")
    ).map { node ->
        if (node.id in stoppedAgentIds || missionId in pausedMissionIds) node.copy(state = AgentState.Stopped) else node
    }

    override suspend fun fetchNeedsYou(): List<NeedsYouItem> =
        needsYouFixture().filterNot { it.requestId in resolvedRequestIds }

    private fun needsYouFixture(): List<NeedsYouItem> = listOf(
        NeedsYouItem(
            requestId = "req-atlas-refresh",
            project = "Atlas",
            mission = "Live courier tracking",
            agent = "Map view",
            machine = "studio-mbp",
            ageLabel = "3m",
            isBlocking = true,
            title = "Choose courier map refresh interval",
            evidenceSummary = "2s keeps pins fluid on LAN; 5s halves battery draw during cellular roaming.",
            options = listOf(
                NeedsYouOption("opt-2s", "2 seconds (Recommended)", true),
                NeedsYouOption("opt-5s", "5 seconds adaptive", false),
                NeedsYouOption("opt-manual", "Manual pull only", false)
            )
        ),
        NeedsYouItem(
            requestId = "req-beacon-ci-92",
            project = "Beacon",
            mission = "Release pipeline #92",
            agent = "CI Verifier",
            machine = "north-box",
            ageLabel = "11m",
            isBlocking = true,
            title = "Beacon #92 failed CI check on integration-smoke",
            evidenceSummary = "2/184 tests failed in checkout_retry_test.rs after flake timeout. Logs attached by reference.",
            options = listOf(
                NeedsYouOption("opt-rerun", "Re-run failed job (Recommended)", true),
                NeedsYouOption("opt-investigate", "Pause merge and inspect logs", false)
            )
        ),
        NeedsYouItem(
            requestId = "req-cedar-grant",
            project = "Cedar",
            mission = "Schema migration audit",
            agent = "Migration reviewer",
            machine = "studio-mbp",
            ageLabel = "19m",
            isBlocking = false,
            title = "Confirm read-only diff export",
            evidenceSummary = "Exports SQL diff summary to artifacts directory.",
            options = listOf(
                NeedsYouOption("opt-allow", "Allow once", true),
                NeedsYouOption("opt-deny", "Skip export", false)
            ),
            desktopOutcome = "Answered on desktop: Allow once"
        ),
        NeedsYouItem(
            requestId = "req-atlas-model-approval",
            project = "Atlas",
            mission = "Live courier tracking",
            agent = "Atlas Coordinator",
            machine = "studio-mbp",
            ageLabel = "4m",
            isBlocking = true,
            title = "Approve scarce model spend for Coordinator",
            evidenceSummary = "Claude Opus is reserved for scarce model work; cluster review needs owner approval.",
            options = listOf(
                NeedsYouOption("opt-allow-scope", "Allow for this scope (Recommended)", true),
                NeedsYouOption("opt-allow-once", "Allow once", false),
                NeedsYouOption("opt-deny", "Deny", false)
            ),
            kind = NeedsYouKind.ModelApproval,
            modelApproval = ModelApprovalDetailRecord(
                roleKey = "coordinator",
                primaryModel = "claude-opus-4.1",
                binding = ModelApprovalBindingRecord(
                    routeSpec = "role:coordinator",
                    selectedModel = "claude-opus-4.1",
                    reasoningEffort = "high",
                    accountId = "acct-claude-team",
                    accountGeneration = 5L,
                    policyRevision = 2L,
                    roleKey = "coordinator"
                )
            )
        ),
        NeedsYouItem(
            requestId = "req-atlas-browser-origin",
            project = "Atlas",
            mission = "Live courier tracking",
            agent = "Map view",
            machine = "studio-mbp",
            ageLabel = "6m",
            isBlocking = true,
            title = "Allow browser tool access to maps.courier.example",
            evidenceSummary = "Map view wants to read an external origin outside the Akort tab group.",
            options = listOf(
                NeedsYouOption("opt-browser-allow-once", "Allow once (Recommended)", true),
                NeedsYouOption("opt-browser-deny", "Deny", false)
            ),
            kind = NeedsYouKind.BrowserOrigin,
            browserOrigin = BrowserOriginDetailRecord(
                binding = tabBindings.firstOrNull(),
                tool = "browser.evaluate",
                targetOrigin = "https://maps.courier.example",
                summary = "External origin pending approval for tab-courier-docs"
            )
        )
    )

    override suspend fun fetchMachines(): List<SovereignMachine> = listOf(
        SovereignMachine("env-studio", "studio-mbp", EnvironmentTransport.Lan, 4, "2s ago", "Load 1.4 · 48% RAM", 2, "15s", isConnected = true, isCurrent = true),
        SovereignMachine("env-north", "north-box", EnvironmentTransport.Tailscale, 28, "6s ago", "Load 2.1 · 61% RAM", 1, "30s", isConnected = true, isCurrent = false),
        SovereignMachine("env-ssh-gpu", "gpu-rack-01", EnvironmentTransport.Ssh, 41, "12s ago", "Load 0.8 · VRAM 62%", 0, "60s", isConnected = true, isCurrent = false),
        SovereignMachine("env-relay", "home-relay", EnvironmentTransport.SelfHostedRelay, 54, "1m ago", "Load 0.3 · Standby", 0, "60s", isConnected = false, isCurrent = false)
    )

    override suspend fun fetchCapabilities(): List<HarnessCapabilityRow> = listOf(
        HarnessCapabilityRow("claude", "Claude", "Connected", List(8) { CapabilitySupport.Supported }),
        HarnessCapabilityRow("codex", "Codex", "Connected", listOf(CapabilitySupport.Supported, CapabilitySupport.Supported, CapabilitySupport.Supported, CapabilitySupport.Supported, CapabilitySupport.Supported, CapabilitySupport.Supported, CapabilitySupport.Supported, CapabilitySupport.Partial)),
        HarnessCapabilityRow("antigravity", "Antigravity", "Connected", List(8) { CapabilitySupport.Supported }),
        HarnessCapabilityRow("opencode", "OpenCode", "Connected", listOf(CapabilitySupport.Supported, CapabilitySupport.Supported, CapabilitySupport.Partial, CapabilitySupport.Supported, CapabilitySupport.Partial, CapabilitySupport.Supported, CapabilitySupport.Partial, CapabilitySupport.Supported)),
        HarnessCapabilityRow("local-v1", "Local /v1 (vLLM · Studio)", "Connected", listOf(CapabilitySupport.Supported, CapabilitySupport.Supported, CapabilitySupport.Partial, CapabilitySupport.Partial, CapabilitySupport.Partial, CapabilitySupport.Supported, CapabilitySupport.Unavailable, CapabilitySupport.Partial)),
        HarnessCapabilityRow("custom-acp", "Custom ACP", "Disabled", listOf(CapabilitySupport.Supported, CapabilitySupport.Partial, CapabilitySupport.Unavailable, CapabilitySupport.Unknown, CapabilitySupport.Partial, CapabilitySupport.Unavailable, CapabilitySupport.Unavailable, CapabilitySupport.Unknown))
    )

    override suspend fun fetchAccounts(): List<AccountRecord> = accounts.toList()

    override suspend fun fetchFallbackPolicy(): FallbackPolicy = fallbackPolicy

    override suspend fun fetchRecoveryBatch(): RecoveryBatch = batch

    override suspend fun listRecoveryLeads(recoveryId: String, pageToken: String?): RecoveryLeadPage =
        RecoveryLeadPage(leads = leads.toList(), pageInfo = PageInfo(null, false))

    override suspend fun resumeAll(recoveryId: String, leadIds: List<String>, idempotencyKey: String): ResumeAllResponse {
        val sorted = leadIds.distinct().sorted()
        val outcomes = mutableListOf<RecoveryLeadOutcome>()
        leads = leads.map { lead ->
            if (sorted.contains(lead.leadId) && lead.unresolved && lead.eligible) {
                val outcome = RecoveryLeadOutcome(lead.leadId, RecoveryOutcomeStatus.RESUMED, detail = "Resumed cleanly")
                outcomes.add(outcome)
                lead.copy(unresolved = false, eligible = false, lastOutcome = outcome)
            } else {
                lead
            }
        }.toMutableList()
        outcomesByKey[idempotencyKey] = outcomes
        val remaining = leads.count { it.unresolved }
        batch = batch.copy(revision = batch.revision + 1L, unresolvedCount = remaining)
        return ResumeAllResponse(recoveryId, outcomes, PageInfo(null, false), remaining)
    }

    override suspend fun listRecoveryOutcomes(recoveryId: String, idempotencyKey: String, pageToken: String?): ResumeAllResponse {
        val outcomes = outcomesByKey[idempotencyKey].orEmpty()
        return ResumeAllResponse(recoveryId, outcomes, PageInfo(null, false), leads.count { it.unresolved })
    }

    override suspend fun setAccountStatus(request: SetAccountStatusRequest): AccountRecord? {
        val idx = accounts.indexOfFirst { it.id == request.accountId }
        if (idx < 0) return null
        val current = accounts[idx]
        val (nextStatus, nextPins) = when {
            request.status == AccountLifecycleStatus.Disconnected &&
                request.drainPolicy == AccountDrainPolicy.KeepPins &&
                current.activePins > 0 -> AccountLifecycleStatus.Draining to current.activePins
            request.status == AccountLifecycleStatus.Disconnected &&
                request.drainPolicy == AccountDrainPolicy.ForceMigratePins -> AccountLifecycleStatus.Disconnected to 0
            else -> request.status to current.activePins
        }
        val updated = current.copy(
            status = nextStatus,
            activePins = nextPins,
            pinGeneration = current.pinGeneration + 1L,
            sampleAge = "just now",
            rolloverNote = if (request.drainPolicy == AccountDrainPolicy.ForceMigratePins) "Pins force-migrated" else current.rolloverNote
        )
        accounts[idx] = updated
        return updated
    }

    override suspend fun setFallbackPolicy(policy: FallbackPolicy): FallbackPolicy {
        fallbackPolicy = policy.copy(revision = fallbackPolicy.revision + 1L)
        return fallbackPolicy
    }

    override suspend fun refreshAccountSources(): List<AccountSourceRecord> = accountSources.toList()

    override suspend fun addAccountSource(input: AccountSourceInput): AccountSourceRecord? {
        if (input.id != null && accountSources.any { it.id == input.id }) return null
        val id = input.id ?: "src-${UUID.randomUUID()}"
        val priority = accountSources.count { it.harnessKey == input.harnessKey && it.enabled }
        val created = AccountSourceRecord(
            id = id,
            revision = 1L,
            kind = input.kind,
            harnessKey = input.harnessKey,
            label = input.label,
            priority = priority,
            enabled = input.enabled,
            baseUrl = input.baseUrl,
            secretRef = input.secretRef,
            upstreamIdentity = input.upstreamIdentity,
            refreshOwner = input.refreshOwner,
            homePath = input.homePath,
            generation = input.generation + 1L,
            accountId = null,
            accountStatus = if (input.enabled) AccountLifecycleStatus.Active else AccountLifecycleStatus.Disabled,
            inCooldown = null,
            activePins = 0L,
            window5h = null,
            window7d = null,
            quotas = emptyList()
        )
        accountSources.add(created)
        return created
    }

    override suspend fun updateAccountSource(input: AccountSourceInput): AccountSourceRecord? {
        val idx = accountSources.indexOfFirst { it.id == input.id }
        if (idx < 0) return null
        val current = accountSources[idx]
        val updated = current.copy(
            revision = current.revision + 1L,
            kind = input.kind,
            label = input.label,
            priority = input.priority,
            enabled = input.enabled,
            baseUrl = input.baseUrl,
            secretRef = input.secretRef,
            upstreamIdentity = input.upstreamIdentity,
            refreshOwner = input.refreshOwner,
            homePath = input.homePath,
            generation = current.generation + 1L,
            accountStatus = if (input.enabled) current.accountStatus else AccountLifecycleStatus.Disabled
        )
        accountSources[idx] = updated
        return updated
    }

    override suspend fun setAccountSourceEnabled(sourceId: String, enabled: Boolean): AccountSourceRecord? {
        val idx = accountSources.indexOfFirst { it.id == sourceId }
        if (idx < 0) return null
        val current = accountSources[idx]
        val updated = current.copy(
            revision = current.revision + 1L,
            enabled = enabled,
            accountStatus = when {
                !enabled -> AccountLifecycleStatus.Disabled
                current.accountStatus == AccountLifecycleStatus.Disabled -> AccountLifecycleStatus.Active
                else -> current.accountStatus
            }
        )
        accountSources[idx] = updated
        return updated
    }

    override suspend fun removeAccountSource(sourceId: String): Boolean {
        val removed = accountSources.removeAll { it.id == sourceId }
        if (removed) {
            accountSources = reindexSources(accountSources)
        }
        return removed
    }

    override suspend fun reorderAccountSources(harnessKey: String, sourceIds: List<String>): List<AccountSourceRecord> {
        val ids = sourceIds.distinct()
        val matching = accountSources.filter { it.harnessKey == harnessKey }
        val orderedMatching = ids.mapNotNull { id -> matching.firstOrNull { it.id == id } } +
            matching.filterNot { it.id in ids }
        val reordered = orderedMatching.mapIndexed { idx, source ->
            source.copy(priority = idx, revision = source.revision + 1L)
        }
        val remaining = accountSources.filterNot { it.harnessKey == harnessKey }
        accountSources = (remaining + reordered).toMutableList()
        return accountSources.filter { it.harnessKey == harnessKey }.sortedBy { it.priority }
    }

    private fun reindexSources(sources: List<AccountSourceRecord>): MutableList<AccountSourceRecord> {
        val byHarness = sources.groupBy { it.harnessKey }
        val priorities = mutableMapOf<String, Int>()
        return sources.map { source ->
            val next = priorities.getOrDefault(source.harnessKey, 0)
            priorities[source.harnessKey] = next + 1
            if (byHarness[source.harnessKey]?.size ?: 0 > 1) source.copy(priority = next) else source
        }.toMutableList()
    }

    override suspend fun approveModel(requestId: String, binding: ModelApprovalBindingRecord): Boolean {
        val resolved = binding.selectedModel.isNotBlank() && fetchNeedsYou().any { it.requestId == requestId }
        if (resolved) resolvedRequestIds.add(requestId)
        return resolved
    }

    override suspend fun denyModel(requestId: String): Boolean {
        val resolved = fetchNeedsYou().any { it.requestId == requestId }
        if (resolved) resolvedRequestIds.add(requestId)
        return resolved
    }

    override suspend fun fetchModelApprovalPolicy(roleKey: String, modelKey: String): ModelApprovalPolicyRecord? =
        modelApprovalPolicies.firstOrNull { it.roleKey == roleKey && it.modelKey == modelKey }

    override suspend fun fetchModelApprovalPolicies(): List<ModelApprovalPolicyRecord> = modelApprovalPolicies.toList()

    override suspend fun saveModelApprovalPolicy(policy: ModelApprovalPolicyRecord): ModelApprovalPolicyRecord {
        val idx = modelApprovalPolicies.indexOfFirst { it.roleKey == policy.roleKey && it.modelKey == policy.modelKey }
        val saved = policy.copy(policyRevision = (modelApprovalPolicies.maxOfOrNull { it.policyRevision } ?: 0L) + 1L)
        if (idx >= 0) modelApprovalPolicies[idx] = saved else modelApprovalPolicies.add(saved)
        return saved
    }

    override suspend fun answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision): Boolean {
        val resolved = fetchNeedsYou().any { it.requestId == requestId }
        if (resolved) resolvedRequestIds.add(requestId)
        return resolved
    }

    override suspend fun refreshTabBindings(): List<BrowserTabBindingRecord> = tabBindings.toList()

    override suspend fun fetchArtifact(artifactId: String, expectedSha256: String, maxBytes: Long?): Result<ArtifactBytesResult> {
        val limit = maxBytes ?: MAX_MOBILE_ARTIFACT_BYTES
        if (limit <= 0L) return Result.failure(IllegalArgumentException("maxBytes must be positive"))
        if (limit > MAX_MOBILE_ARTIFACT_BYTES) {
            return Result.failure(IllegalArgumentException("maxBytes exceeds MAX_MOBILE_ARTIFACT_BYTES"))
        }
        if (isOffline) return Result.failure(IllegalStateException("fetchArtifact is not allowed while offline"))
        val attachment = threadFixture().flatMap { it.attachments }.firstOrNull { it.artifactId == artifactId }
            ?: return Result.failure(NoSuchElementException("Unknown artifact $artifactId"))
        val bytes = artifactBytes[artifactId] ?: return Result.failure(NoSuchElementException("Unknown artifact $artifactId"))
        if (bytes.size.toLong() > limit) {
            return Result.failure(IllegalArgumentException("Artifact $artifactId exceeds max bytes"))
        }
        val actualSha256 = sha256Hex(bytes)
        if (!actualSha256.equals(expectedSha256, ignoreCase = true) ||
            !actualSha256.equals(attachment.sha256, ignoreCase = true)
        ) {
            return Result.failure(IllegalStateException("Artifact digest mismatch for $artifactId"))
        }
        return Result.success(ArtifactBytesResult(artifactId, actualSha256, bytes.size.toLong(), bytes.copyOf()))
    }

    override suspend fun latestHandoff(threadId: String): HandoffNoticeRecord? =
        fetchThreadMessages(threadId).lastOrNull { it.handoff != null }?.handoff

    override suspend fun switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy): Boolean =
        agentId.isNotBlank() && target.environmentId.isNotBlank() && target.harnessKey.isNotBlank()

    override suspend fun restartAgent(agentId: String, contextPolicy: ContextPolicy): Boolean = agentId.isNotBlank()

    override suspend fun failbackAgent(agentId: String, pinGeneration: Long): Boolean = agentId.isNotBlank() && pinGeneration > 0L

    override suspend fun handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: Long): Boolean =
        missionId.isNotBlank() && destinationEnvironmentId.isNotBlank() && handoffFence >= 0L

    override suspend fun refreshDesignGate(nodeId: String): DesignGateRecord? = designGates.firstOrNull { it.nodeId == nodeId }

    override suspend fun approveDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, contentDigest: String): Boolean {
        val idx = designGates.indexOfFirst { it.nodeId == nodeId }
        if (idx < 0) return false
        val current = designGates[idx]
        val structural = current.nodeStructuralRevision ?: return false
        val artifact = current.artifact ?: return false
        if (structural != reviewedStructuralRevision || artifact.revision != artifactRevision || artifact.contentDigest != contentDigest) {
            return false
        }
        designGates[idx] = current.copy(state = DesignGateState.Approved, decidedBy = "Owner", reason = "Approved", decidedAtMs = System.currentTimeMillis())
        return true
    }

    override suspend fun reviseDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, feedback: String): Boolean {
        val idx = designGates.indexOfFirst { it.nodeId == nodeId }
        if (idx < 0) return false
        val current = designGates[idx]
        val structural = current.nodeStructuralRevision ?: return false
        val artifact = current.artifact ?: return false
        if (structural != reviewedStructuralRevision || artifact.revision != artifactRevision) return false
        designGates[idx] = current.copy(state = DesignGateState.Revise, decidedBy = "Owner", reason = feedback, decidedAtMs = System.currentTimeMillis())
        return true
    }

    override suspend fun waiveDesignGate(nodeId: String, reviewedStructuralRevision: Long, reason: String): Boolean {
        val idx = designGates.indexOfFirst { it.nodeId == nodeId }
        if (idx < 0) return false
        val current = designGates[idx]
        val structural = current.nodeStructuralRevision ?: return false
        if (structural != reviewedStructuralRevision) return false
        designGates[idx] = current.copy(state = DesignGateState.Waived, decidedBy = "Owner", reason = reason, decidedAtMs = System.currentTimeMillis())
        return true
    }

    override suspend fun adoptAgent(nodeId: String, agentId: String): Boolean {
        if (planAdoptions.any { it.nodeId == nodeId && it.agentId == agentId }) return false
        planAdoptions.add(PlanAdoptionRecord(agentId = agentId, nodeId = nodeId, adoptedAtSha = "a3c9f21", adoptedAtMs = System.currentTimeMillis()))
        return true
    }

    override suspend fun inspectLane(nodeId: String): LaneInspectionRecord? {
        val gate = designGates.firstOrNull { it.nodeId == nodeId } ?: return null
        return LaneInspectionRecord(
            nodeId = nodeId,
            missionId = gate.missionId,
            untriagedCount = 0L,
            blockingOpenCount = if (gate.state == DesignGateState.Pending) 1L else 0L,
            reviewRounds = 1,
            verdict = if (gate.state == DesignGateState.Approved) "approved" else null,
            reviewedSha = "a3c9f21",
            adoption = planAdoptions.firstOrNull { it.nodeId == nodeId },
            nodeStructuralRevision = gate.nodeStructuralRevision
        )
    }

    override suspend fun refreshThreadReadGrants(): List<ThreadReadGrantRecord> = threadReadGrants.toList()

    override suspend fun createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind): Boolean {
        val missionId = fetchMissions().firstOrNull { it.rootThreadId == threadId }?.id
            ?: fetchTreeNodes("mission-atlas").firstOrNull { it.threadId == threadId }?.missionId
            ?: return false
        val existing = threadReadGrants.indexOfFirst {
            it.threadId == threadId && it.granteeId == granteeId && it.revokedAtMs == null
        }
        if (existing >= 0) return false
        threadReadGrants.add(
            ThreadReadGrantRecord(
                id = "grant-${UUID.randomUUID()}",
                revision = 1L,
                threadId = threadId,
                missionId = missionId,
                granteeId = granteeId,
                granteeKind = granteeKind,
                grantedBy = "Owner",
                createdAtMs = System.currentTimeMillis()
            )
        )
        return true
    }

    override suspend fun revokeThreadReadGrant(grantId: String): Boolean {
        val idx = threadReadGrants.indexOfFirst { it.id == grantId }
        if (idx < 0) return false
        val current = threadReadGrants[idx]
        if (current.revokedAtMs != null) return false
        threadReadGrants[idx] = current.copy(
            revision = current.revision + 1L,
            revokedAtMs = System.currentTimeMillis(),
            revokedBy = "Owner"
        )
        return true
    }

    override suspend fun refreshMissionRoi(missionId: String): MissionRoiSummaryRecord? = missionRoiSummaries[missionId]

    override suspend fun fetchDelegationEfficiency(): DelegationEfficiencyRecord? = delegationEfficiency

    override suspend fun refreshDocs(projectId: String, kind: DocKind?): List<DocMetaRecord> =
        docsIndexCatalog.filter { kind == null || it.kind == kind }

    override suspend fun searchDocs(projectId: String, query: String, kind: DocKind?): List<DocSectionHitRecord> {
        val trimmed = query.trim()
        if (trimmed.isEmpty()) return emptyList()
        return docsIndexCatalog
            .filter { kind == null || it.kind == kind }
            .filter { doc ->
                doc.title.contains(trimmed, ignoreCase = true) ||
                    doc.summary.contains(trimmed, ignoreCase = true) ||
                    doc.tags.any { it.contains(trimmed, ignoreCase = true) }
            }
            .map { doc ->
                DocSectionHitRecord(
                    docId = doc.id,
                    relPath = doc.relPath,
                    heading = doc.title,
                    snippet = doc.summary,
                    score = if (doc.title.contains(trimmed, ignoreCase = true)) 1.0 else 0.5,
                    sectionSlug = doc.title.lowercase().replace(' ', '-'),
                    tokenEstimate = doc.tokenEstimate
                )
            }
    }

    override suspend fun readDoc(projectId: String, docId: String, tocOnly: Boolean, section: String?): DocReadResultRecord? {
        val meta = docsIndexCatalog.firstOrNull { it.id == docId } ?: return null
        val content = if (tocOnly) {
            DocContent.Toc(
                entries = listOf(
                    DocTocEntryRecord("Overview", 1, 120L),
                    DocTocEntryRecord(section ?: "Details", 2, meta.tokenEstimate)
                )
            )
        } else {
            DocContent.Body(
                markdown = if (section.isNullOrBlank()) {
                    "# ${meta.title}\n\n${meta.summary}"
                } else {
                    "## $section\n\n${meta.summary}"
                }
            )
        }
        return DocReadResultRecord(meta, content)
    }

    override suspend fun refreshStaleDocs(projectId: String): List<DocMetaRecord> = docsIndexCatalog.filter { it.stale }

    override suspend fun refreshUpdateStatus(): UpdateStatusRecord? = updateStatus

    override suspend fun checkForUpdate(manifestUrl: String?): UpdateStatusRecord? {
        val policy = updateStatus.policy
        val nextPolicy = if (manifestUrl != null) policy?.copy(manifestUrl = manifestUrl) ?: UpdatePolicyRecord(true, false, UpdateChannel.Stable, 90, manifestUrl) else policy
        updateStatus = updateStatus.copy(
            phase = UpdatePhase.Available,
            policy = nextPolicy,
            available = UpdateCandidateRecord(
                version = "1.0.1",
                sourceSha = "d4e5f601",
                minSchemaVersion = 1,
                target = "android",
                sha256 = "sha256:0c8e2a1f",
                sizeBytes = 8_912_000L,
                changelog = "Bridge parity and artifact preview fixes",
                url = "https://updates.akort.example/android/1.0.1.apk"
            ),
            lastCheckedAtMs = System.currentTimeMillis(),
            lastError = null
        )
        return updateStatus
    }

    override suspend fun stageUpdate(version: String): UpdateStatusRecord? {
        val candidate = updateStatus.available?.takeIf { it.version == version } ?: return null
        updateStatus = updateStatus.copy(phase = UpdatePhase.Staged, staged = candidate, progress = UpdateProgressRecord(candidate.sizeBytes, candidate.sizeBytes))
        return updateStatus
    }

    override suspend fun applyUpdate(version: String, target: UpdateApplyTarget?, drainMode: UpdateDrainMode?, graceSecs: Int?): UpdateStatusRecord? {
        val candidate = (updateStatus.staged ?: updateStatus.available)?.takeIf { it.version == version } ?: return null
        updateStatus = updateStatus.copy(
            phase = UpdatePhase.Applying,
            staged = candidate,
            pendingTarget = target,
            activeUpdateId = "update-${UUID.randomUUID()}"
        )
        return updateStatus
    }

    override suspend fun cancelUpdate(version: String?): UpdateStatusRecord? {
        if (version != null && updateStatus.activeUpdateId == null && updateStatus.available?.version != version && updateStatus.staged?.version != version) {
            return null
        }
        updateStatus = updateStatus.copy(phase = UpdatePhase.Idle, activeUpdateId = null, pendingTarget = null)
        return updateStatus
    }

    override suspend fun saveUpdatePolicy(policy: UpdatePolicyRecord): UpdateStatusRecord? {
        updateStatus = updateStatus.copy(policy = policy)
        return updateStatus
    }

    override suspend fun cancelOutboxEntry(clientRequestId: String): Boolean {
        val removed = pendingOutbox.removeAll { it.clientRequestId == clientRequestId }
        return removed
    }

    override suspend fun editOutboxEntry(clientRequestId: String, newBody: String): PendingOutboxItem? {
        val trimmed = newBody.trim()
        if (trimmed.isEmpty()) return null
        val idx = pendingOutbox.indexOfFirst { it.clientRequestId == clientRequestId }
        if (idx < 0) return null
        val updated = pendingOutbox[idx].copy(body = trimmed)
        pendingOutbox[idx] = updated
        return updated
    }

    override suspend fun flushOutbox(): List<PendingOutboxItem> {
        val flushed = pendingOutbox.toList()
        pendingOutbox.clear()
        return flushed
    }

    override suspend fun fetchPairedHosts(): List<PairedHostRecord> = pairedHosts.toList()

    override suspend fun beginPairingQr(qrText: String, address: String): PendingPairingRecord? {
        if (qrText.isBlank() || address.isBlank()) return null
        val pending = PendingPairingRecord(
            pendingId = "pending-${UUID.randomUUID()}",
            envId = "env-pair-${pairedHosts.size + 1}",
            address = address,
            deviceId = "android-local",
            deviceFingerprint = "fp-device-pending",
            originFingerprint = "fp-origin-pending",
            spkiFingerprint = "spki-pending",
            grantedScopes = listOf("read", "write"),
            offerExpiresAtMs = System.currentTimeMillis() + 120_000L,
            confirmByMs = System.currentTimeMillis() + 60_000L,
            originKeyChanged = false,
            replacesExisting = pairedHosts.any { it.address == address }
        )
        pendingPairing = pending
        return pending
    }

    override suspend fun beginPairingTyped(address: String, code: String): PendingPairingRecord? {
        if (address.isBlank() || code.isBlank()) return null
        return beginPairingQr("akort://pair?address=$address&code=$code", address)
    }

    override suspend fun confirmPairing(pendingId: String): PairedHostRecord? {
        val pending = pendingPairing?.takeIf { it.pendingId == pendingId } ?: return null
        val host = PairedHostRecord(
            envId = pending.envId,
            address = pending.address,
            deviceId = pending.deviceId,
            deviceFingerprint = pending.deviceFingerprint,
            originFingerprint = pending.originFingerprint,
            spkiFingerprint = pending.spkiFingerprint,
            scopes = pending.grantedScopes,
            pairedAtMs = System.currentTimeMillis(),
            status = HostStatus.Ready,
            modes = HostModesRecord(
                directEndpoint = pending.address,
                coordinationUrl = null,
                publicEndpoint = null,
                publicAllowedCidrs = emptyList(),
                publicAllowsAnyAddress = false,
                order = if (pending.address != null) listOf(RouteMode.Direct) else listOf(RouteMode.Coordination),
                hops = pending.address?.let { listOf(RouteHopRecord(RouteKind.DirectTls, it)) } ?: emptyList()
            ),
            retiredIntentCount = 0L
        )
        pairedHosts.removeAll { it.envId == host.envId }
        pairedHosts.add(host)
        pendingPairing = null
        return host
    }

    override suspend fun rejectPairing(pendingId: String): Boolean {
        if (pendingPairing?.pendingId != pendingId) return false
        pendingPairing = null
        return true
    }

    override suspend fun forgetHost(envId: String): Boolean {
        return pairedHosts.removeAll { it.envId == envId }
    }

    override suspend fun enableCoordination(envId: String, coordinationUrl: String): HostModesRecord? =
        updateHostModes(envId) { modes ->
            val order = (listOf(RouteMode.Direct, RouteMode.Coordination) + modes.order.filter { it != RouteMode.Direct && it != RouteMode.Coordination }).distinct()
            modes.copy(
                coordinationUrl = coordinationUrl,
                order = order,
                hops = order.mapNotNull { mode ->
                    when (mode) {
                        RouteMode.Direct -> modes.directEndpoint?.let { RouteHopRecord(RouteKind.DirectTls, it) }
                        RouteMode.Coordination -> RouteHopRecord(RouteKind.Coord, coordinationUrl)
                        RouteMode.DirectPublic -> modes.publicEndpoint?.let { RouteHopRecord(RouteKind.DirectTls, it) }
                    }
                }
            )
        }

    override suspend fun disableCoordination(envId: String): HostModesRecord? =
        updateHostModes(envId) { modes ->
            val order = modes.order.filter { it != RouteMode.Coordination }
            modes.copy(
                coordinationUrl = null,
                order = order.ifEmpty { listOf(RouteMode.Direct) },
                hops = modes.hops.filterNot { it.kind == RouteKind.Coord }
            )
        }

    override suspend fun enableDirectPublic(envId: String, endpoint: String, allowedCidrs: List<String>, riskAcknowledged: Boolean): HostModesRecord? {
        if (!riskAcknowledged) return null
        val cidrs = allowedCidrs.filter { it.isNotBlank() }
        val allowsAny = cidrs.any { it == "0.0.0.0/0" || it == "::/0" }
        return updateHostModes(envId) { modes ->
            val order = (modes.order + RouteMode.DirectPublic).distinct()
            modes.copy(
                publicEndpoint = endpoint,
                publicAllowedCidrs = cidrs,
                publicAllowsAnyAddress = allowsAny,
                order = order,
                hops = modes.hops.filterNot { it.kind == RouteKind.DirectTls && it.endpoint == modes.publicEndpoint } + RouteHopRecord(RouteKind.DirectTls, endpoint)
            )
        }
    }

    override suspend fun disableDirectPublic(envId: String): HostModesRecord? =
        updateHostModes(envId) { modes ->
            val order = modes.order.filter { it != RouteMode.DirectPublic }.ifEmpty { listOf(RouteMode.Direct) }
            modes.copy(
                publicEndpoint = null,
                publicAllowedCidrs = emptyList(),
                publicAllowsAnyAddress = false,
                order = order,
                hops = modes.hops.filterNot { it.endpoint == modes.publicEndpoint }
            )
        }

    override suspend fun setRouteOrder(envId: String, order: List<RouteMode>): HostModesRecord? =
        updateHostModes(envId) { modes ->
            val normalized = order.distinct()
            val hops = normalized.mapNotNull { mode ->
                when (mode) {
                    RouteMode.Direct -> modes.directEndpoint?.let { RouteHopRecord(RouteKind.DirectTls, it) }
                    RouteMode.Coordination -> modes.coordinationUrl?.let { RouteHopRecord(RouteKind.Coord, it) }
                    RouteMode.DirectPublic -> modes.publicEndpoint?.let { RouteHopRecord(RouteKind.DirectTls, it) }
                }
            }
            modes.copy(order = normalized, hops = hops)
        }

    override suspend fun discardRetiredIntents(envId: String, clientRequestIds: List<String>): Int {
        if (clientRequestIds.isEmpty()) return 0
        val entries = retiredIntentsByEnv[envId] ?: return 0
        val requested = clientRequestIds.toSet()
        val before = entries.size
        entries.removeAll { it.clientRequestId in requested }
        val removed = before - entries.size
        val idx = pairedHosts.indexOfFirst { it.envId == envId }
        if (idx >= 0) {
            pairedHosts[idx] = pairedHosts[idx].copy(retiredIntentCount = entries.size.toLong())
        }
        return removed
    }

    override suspend fun fetchRetiredIntents(envId: String): List<PendingOutboxItem> =
        retiredIntentsByEnv[envId].orEmpty().toList()

    override suspend fun revokeDevice(deviceId: String): ReceiptRecord {
        val clientRequestId = UUID.randomUUID().toString()
        if (isOffline) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "OFFLINE_ACTION_FORBIDDEN")
        val idx = shadowDevices.indexOfFirst { it.id == deviceId }
        if (idx < 0) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "NOT_FOUND")
        receiptRevision += 1L
        val current = shadowDevices[idx]
        shadowDevices[idx] = current.copy(revision = current.revision + 1uL, revoked = true)
        return ReceiptRecord(clientRequestId, ReceiptPhase.Completed, receiptRevision, resultId = deviceId)
    }

    override suspend fun registerPushToken(token: String, privacy: PushPrivacy): ReceiptRecord {
        val clientRequestId = UUID.randomUUID().toString()
        if (token.isBlank()) return ReceiptRecord(clientRequestId, ReceiptPhase.Rejected, receiptRevision, issueCode = "INVALID_TOKEN")
        receiptRevision += 1L
        registeredPushToken = token.trim()
        return ReceiptRecord(clientRequestId, ReceiptPhase.Completed, receiptRevision, resultId = registeredPushToken)
    }

    override suspend fun unregisterPushToken(): ReceiptRecord {
        val clientRequestId = UUID.randomUUID().toString()
        receiptRevision += 1L
        registeredPushToken = null
        return ReceiptRecord(clientRequestId, ReceiptPhase.Completed, receiptRevision)
    }

    override suspend fun suspendSync() {
        syncSuspended = true
    }

    override suspend fun resumeSync() {
        syncSuspended = false
    }

    override fun isSyncSuspended(): Boolean = syncSuspended

    override suspend fun listTranscriptPage(
        threadId: String,
        pageToken: String?,
        afterOrdinal: Long?,
        tail: Int?,
        maxTokens: Int?,
        maxItems: Int?
    ): TranscriptPageRecord {
        var messages = fetchThreadMessages(threadId)
        if (afterOrdinal != null) messages = messages.filter { it.ordinal > afterOrdinal }
        if (tail != null && tail >= 0) messages = messages.takeLast(tail)
        if (maxItems != null && maxItems >= 0) messages = messages.take(maxItems)
        return TranscriptPageRecord(
            messages = messages,
            pageInfo = PageInfo(null, false),
            truncated = false,
            nextAfterOrdinal = messages.lastOrNull()?.ordinal
        )
    }

    override suspend fun listMissionsPage(projectId: String?, pageToken: String?): CursorPage<MissionRow> {
        val rows = fetchMissions().filter { projectId == null || it.project == projectId }
        return CursorPage(rows, PageInfo(null, false))
    }

    override suspend fun listRequestsPage(missionId: String?, pageToken: String?): CursorPage<NeedsYouItem> =
        CursorPage(fetchNeedsYou(), PageInfo(null, false))

    override suspend fun listDevicesPage(pageToken: String?): CursorPage<MobilePairedDevice> =
        CursorPage(shadowDevices.toList(), PageInfo(null, false))

    override suspend fun listMarkersPage(threadId: String, pageToken: String?): CursorPage<MobileMarker> =
        CursorPage(emptyList(), PageInfo(null, false))

    override suspend fun docsForFiles(projectId: String, paths: List<String>): DocsForFilesRecord {
        val matching = docsIndexCatalog.filter { doc ->
            paths.any { path -> doc.ownsPaths.any { prefix -> path.startsWith(prefix) } }
        }
        return DocsForFilesRecord(matching, truncated = false)
    }

    override suspend fun markDocVerified(projectId: String, docId: String, commit: String): Boolean {
        val idx = docsIndexCatalog.indexOfFirst { it.id == docId }
        if (idx < 0) return false
        val current = docsIndexCatalog[idx]
        docsIndexCatalog[idx] = current.copy(
            lastVerifiedCommit = commit,
            stale = false,
            staleFiles = emptyList(),
            revision = current.revision + 1L
        )
        return true
    }

    override suspend fun upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: Long): ReceiptRecord {
        require(expectedRevision >= 0L) { "expectedRevision must be non-negative" }
        val clientRequestId = UUID.randomUUID().toString()
        receiptRevision += 1L
        val idx = docsIndexCatalog.indexOfFirst { it.relPath == relPath }
        val docId = if (idx >= 0) {
            val current = docsIndexCatalog[idx]
            docsIndexCatalog[idx] = current.copy(revision = current.revision + 1L, stale = false, staleFiles = emptyList())
            current.id
        } else {
            val id = "doc-${UUID.randomUUID()}"
            docsIndexCatalog.add(
                DocMetaRecord(
                    id = id,
                    kind = DocKind.Domain,
                    title = relPath.substringAfterLast('/'),
                    summary = markdown.lines().firstOrNull { it.isNotBlank() }.orEmpty(),
                    ownsPaths = emptyList(),
                    tags = emptyList(),
                    lastVerifiedCommit = "HEAD",
                    stale = false,
                    staleFiles = emptyList(),
                    tokenEstimate = (markdown.length / 4L).coerceAtLeast(1L),
                    revision = 1L,
                    relPath = relPath
                )
            )
            id
        }
        return ReceiptRecord(clientRequestId, ReceiptPhase.Completed, receiptRevision, resultId = docId)
    }

    override suspend fun rebuildDocsIndex(projectId: String): Boolean = true

    private fun updateHostModes(envId: String, transform: (HostModesRecord) -> HostModesRecord): HostModesRecord? {
        val idx = pairedHosts.indexOfFirst { it.envId == envId }
        if (idx < 0) return null
        val current = pairedHosts[idx]
        val next = transform(current.modes)
        pairedHosts[idx] = current.copy(modes = next)
        return next
    }

}

data class AkortUiState(
    val backendMode: BackendMode = BackendMode.Grpc(""),
    val missions: List<MissionRow> = emptyList(),
    val messagesByThread: Map<String, List<ThreadMessage>> = emptyMap(),
    val treeNodes: List<TreeNodeRow> = emptyList(),
    val needsYouItems: List<NeedsYouItem> = emptyList(),
    val machines: List<SovereignMachine> = emptyList(),
    val capabilities: List<HarnessCapabilityRow> = emptyList(),
    val accounts: List<AccountRecord> = emptyList(),
    val fallbackPolicy: FallbackPolicy? = null,
    val recoveryBatch: RecoveryBatch? = null,
    val recoveryLeads: List<RecoveryLeadEntry> = emptyList(),
    val recoveryOutcomesByLead: Map<String, RecoveryLeadOutcome> = emptyMap(),
    val isRecoveryBannerDismissed: Boolean = false,
    val isResumingRecovery: Boolean = false,
    /** The host the composers and their drafts belong to; it changes with the screen, not with the session. */
    val composerEnvironmentId: String = "",
    val drafts: Drafts = Drafts(),
    val pendingOutbox: List<PendingOutboxItem> = emptyList(),
    val isEnvironmentDisconnected: Boolean = false,
    val accountSources: List<AccountSourceRecord> = emptyList(),
    val modelApprovalPolicies: List<ModelApprovalPolicyRecord> = emptyList(),
    val tabBindings: List<BrowserTabBindingRecord> = emptyList(),
    val designGates: List<DesignGateRecord> = emptyList(),
    val designArtifacts: List<DesignArtifactRecord> = emptyList(),
    val planAdoptions: List<PlanAdoptionRecord> = emptyList(),
    val threadReadGrants: List<ThreadReadGrantRecord> = emptyList(),
    val delegationEfficiency: DelegationEfficiencyRecord? = null,
    val missionRoiSummaries: Map<String, MissionRoiSummaryRecord> = emptyMap(),
    val docsIndex: List<DocMetaRecord> = emptyList(),
    val staleDocs: List<DocMetaRecord> = emptyList(),
    val updateStatus: UpdateStatusRecord? = null,
    val staleCollections: Set<String> = emptySet(),
    val lastBridgeError: String? = null,
    val pairedHosts: List<PairedHostRecord> = emptyList(),
    val pendingPairing: PendingPairingRecord? = null,
    val connectionError: String? = null,
    val isBootstrapping: Boolean = false,
    val hasActiveSession: Boolean = false,
    val isSyncSuspended: Boolean = false,
    val pairedDevices: List<MobilePairedDevice> = emptyList(),
    val pendingDeepLink: MobileDeepLinkTarget? = null,
    val activeDeepLinkPrId: String? = null,
    val activeDeepLinkDoc: MobileDeepLinkTarget.Doc? = null,
    val registeredPushToken: String? = null
) {
    /** The draft of the host on screen for a thread id or one of [DraftKeys]. */
    fun composerDraft(key: String): ComposerDraft = drafts[DraftSlot(composerEnvironmentId, key)]

    /** The edited text of a queued message; it belongs to the host the message waits for. */
    fun outboxEdit(item: PendingOutboxItem): ComposerDraft =
        drafts[DraftSlot(item.environmentId, DraftKeys.outboxEdit(item.clientRequestId))]

    val confirmedRecoveryBannerCount: Int
        get() = if (!isRecoveryBannerDismissed && recoveryBatch != null && recoveryBatch.unresolvedCount > 0) {
            recoveryBatch.unresolvedCount
        } else {
            0
        }
}

class AkortMobileViewModel(
    private val client: AkortMobileClient,
    private val lastHostPreference: LastHostPreference? = null
) : ViewModel() {
    private val _uiState = MutableStateFlow(
        AkortUiState(
            backendMode = client.mode,
            hasActiveSession = client.hasActiveSession(),
            composerEnvironmentId = client.sessionEnvironmentId()
        )
    )
    val uiState: StateFlow<AkortUiState> = _uiState.asStateFlow()

    private var snapshotSubscription: Long? = null
    private val snapshotRefreshLock = Any()
    private var snapshotRefreshGeneration = 0L
    private var snapshotRefreshRunning = false
    private var snapshotRefreshPending = false
    private val snapshotRefreshMutex = Mutex()
    private val recoveryGroupKeys = mutableMapOf<String, String>()
    private val missionTreeGeneration = AtomicLong(0L)
    private val missionTreeMutex = Mutex()
    @Volatile
    private var desiredMissionTreeId: String? = null
    private var openedMissionTreeId: String? = null
    private val threadTranscriptGenerations = ConcurrentHashMap<String, Long>()
    private val nextThreadTranscriptGen = AtomicLong(0L)
    /** Held while one draft is stored; it is fair, so drafts are stored in the order of the taps. */
    private val handoffMutex = Mutex()
    @Volatile
    private var pendingPushRegistration: Pair<String, PushPrivacy>? = null

    init {
        viewModelScope.launch { bootstrap() }
        subscribeToSnapshots()
    }

    override fun onCleared() {
        snapshotSubscription?.let { client.unsubscribeSnapshots(it) }
        snapshotSubscription = null
        client.close()
        super.onCleared()
    }

    private fun subscribeToSnapshots() {
        snapshotSubscription?.let { client.unsubscribeSnapshots(it) }
        snapshotSubscription = client.observeSnapshots { requestSnapshotRefresh() }
    }

    private fun requestSnapshotRefresh() {
        val generation = synchronized(snapshotRefreshLock) {
            if (snapshotRefreshRunning) {
                snapshotRefreshPending = true
                return
            }
            snapshotRefreshRunning = true
            snapshotRefreshPending = false
            snapshotRefreshGeneration += 1L
            snapshotRefreshGeneration
        }
        val job = viewModelScope.launch {
            try {
                while (true) {
                    refreshFromSnapshot()
                    val shouldContinue = synchronized(snapshotRefreshLock) {
                        if (snapshotRefreshPending) {
                            snapshotRefreshPending = false
                            true
                        } else {
                            if (snapshotRefreshGeneration == generation) {
                                snapshotRefreshRunning = false
                            }
                            false
                        }
                    }
                    if (!shouldContinue) return@launch
                }
            } catch (error: Throwable) {
                synchronized(snapshotRefreshLock) {
                    if (snapshotRefreshGeneration == generation) {
                        snapshotRefreshRunning = false
                    }
                }
                throw error
            }
        }
        job.invokeOnCompletion {
            synchronized(snapshotRefreshLock) {
                if (snapshotRefreshGeneration == generation) {
                    snapshotRefreshRunning = false
                }
            }
        }
    }

    private fun mergeFallbackPolicy(current: FallbackPolicy?, incoming: FallbackPolicy?): FallbackPolicy? {
        if (incoming == null) return current
        if (current != null && current.id == incoming.id && incoming.revision < current.revision) return current
        return incoming
    }

    suspend fun refreshFromSnapshot() {
        snapshotRefreshMutex.lock()
        try {
            if (!client.hasActiveSession()) return
            val record = client.fetchSnapshotRecord() ?: return
            val current = _uiState.value
            val targetGen = missionTreeGeneration.get()
            val treeMissionId = desiredMissionTreeId ?: current.treeNodes.firstOrNull()?.missionId ?: record.missions.firstOrNull()?.id
            val tree = treeMissionId?.let { client.fetchTreeNodes(it) }.orEmpty()
            val messages = current.messagesByThread.keys.associateWith { client.fetchThreadMessages(it) }
            val outbox = client.fetchPendingOutbox()
            _uiState.update { state ->
                val resolvedTree = if (missionTreeGeneration.get() == targetGen) tree else state.treeNodes
                state.copy(
                    backendMode = client.mode,
                    hasActiveSession = client.hasActiveSession(),
                    isSyncSuspended = client.isSyncSuspended(),
                    missions = record.missions,
                    needsYouItems = record.needsYou,
                    accounts = record.accounts,
                    fallbackPolicy = mergeFallbackPolicy(state.fallbackPolicy, record.fallbackPolicy),
                    accountSources = record.accountSources,
                    modelApprovalPolicies = record.modelApprovalPolicies,
                    designGates = record.designGates,
                    designArtifacts = record.designArtifacts,
                    planAdoptions = record.planAdoptions,
                    threadReadGrants = record.threadReadGrants,
                    tabBindings = record.tabBindings,
                    updateStatus = record.updateStatus ?: state.updateStatus,
                    missionRoiSummaries = record.missionRoiSummaries,
                    delegationEfficiency = record.delegationEfficiency ?: state.delegationEfficiency,
                    staleCollections = record.staleCollections,
                    isEnvironmentDisconnected = record.isOffline,
                    treeNodes = resolvedTree,
                    messagesByThread = state.messagesByThread + messages,
                    pendingOutbox = outbox,
                    lastBridgeError = record.outboxError ?: state.lastBridgeError
                )
            }
            record.recoveryBanner?.let { applyConfirmedRecoveryBatch(it) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Throwable) {
            reportBridgeError(error)
        } finally {
            snapshotRefreshMutex.unlock()
        }
    }

    fun retryBootstrap() {
        viewModelScope.launch { bootstrap() }
    }

    private fun deepLinkEnvironmentId(target: MobileDeepLinkTarget?): String? = when (target) {
        is MobileDeepLinkTarget.Mission -> target.environmentId
        is MobileDeepLinkTarget.Thread -> target.environmentId
        is MobileDeepLinkTarget.NeedsYou -> target.environmentId
        is MobileDeepLinkTarget.Pr -> target.environmentId
        is MobileDeepLinkTarget.Doc -> target.environmentId
        null -> null
    }?.takeIf { it.isNotBlank() }

    suspend fun bootstrap() {
        _uiState.update { it.copy(isBootstrapping = true, connectionError = null) }
        try {
            val pairedHosts = client.fetchPairedHosts()
            if (!client.hasActiveSession()) {
                val deepLinkEnvId = deepLinkEnvironmentId(_uiState.value.pendingDeepLink)
                    ?.takeIf { envId -> pairedHosts.any { it.envId == envId } }
                val preferredEnvId = deepLinkEnvId
                    ?: lastHostPreference?.getLastHostId()
                        ?.takeIf { envId -> pairedHosts.any { it.envId == envId } }
                    ?: pairedHosts.firstOrNull { it.status == HostStatus.Ready }?.envId
                if (preferredEnvId != null) {
                    try {
                        val connected = client.connectHost(preferredEnvId)
                        if (connected) {
                            lastHostPreference?.setLastHostId(preferredEnvId)
                            showHost(preferredEnvId)
                            subscribeToSnapshots()
                        } else {
                            _uiState.update {
                                it.copy(
                                    backendMode = client.mode,
                                    pairedHosts = pairedHosts,
                                    hasActiveSession = false,
                                    isEnvironmentDisconnected = true,
                                    connectionError = "Could not connect to host $preferredEnvId",
                                    lastBridgeError = "Could not connect to host $preferredEnvId"
                                )
                            }
                            return
                        }
                    } catch (cancelled: CancellationException) {
                        throw cancelled
                    } catch (error: Throwable) {
                        val detail = error.message ?: error::class.simpleName ?: "Connection failed"
                        _uiState.update {
                            it.copy(
                                backendMode = client.mode,
                                pairedHosts = pairedHosts,
                                hasActiveSession = false,
                                isEnvironmentDisconnected = true,
                                connectionError = detail,
                                lastBridgeError = detail
                            )
                        }
                        return
                    }
                }
            }
            if (!client.hasActiveSession()) {
                _uiState.update {
                    it.copy(
                        backendMode = client.mode,
                        pairedHosts = pairedHosts,
                        hasActiveSession = false,
                        isEnvironmentDisconnected = true,
                        connectionError = null,
                        lastBridgeError = null
                    )
                }
                return
            }
            client.refreshSnapshot()
            client.sessionEnvironmentId().takeIf { it.isNotEmpty() }?.let { showHost(it) }
            val missions = client.fetchMissions()
            val firstMission = missions.firstOrNull()
            val (bootstrapTreeGen, bootstrapTreeMissionId) = missionTreeMutex.withLock {
                val currentDesired = desiredMissionTreeId
                val targetId = currentDesired?.takeIf { id -> missions.any { it.id == id } } ?: firstMission?.id
                val gen = if (currentDesired == null) {
                    desiredMissionTreeId = targetId
                    missionTreeGeneration.incrementAndGet()
                } else {
                    missionTreeGeneration.get()
                }
                if (targetId != null && openedMissionTreeId != targetId) {
                    openedMissionTreeId?.let { prev -> client.closeMissionTree(prev) }
                    client.openMissionTree(targetId)
                    openedMissionTreeId = targetId
                } else if (targetId == null) {
                    openedMissionTreeId = null
                }
                gen to targetId
            }
            if (firstMission != null) {
                client.openThreadTranscript(firstMission.rootThreadId)
            }
            val needsYou = client.fetchNeedsYou()
            val machines = client.fetchMachines()
            val capabilities = client.fetchCapabilities()
            val accounts = client.fetchAccounts()
            var bootstrapError: String? = null
            val policy = try {
                client.fetchFallbackPolicy()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Throwable) {
                bootstrapError = error.message ?: error::class.simpleName
                null
            }
            val batch = client.fetchRecoveryBatch()
            val leads = batch?.let { listAllRecoveryLeads(it.recoveryId) }.orEmpty()
            val tree = bootstrapTreeMissionId?.let { client.fetchTreeNodes(it) }.orEmpty()
            val rootMessages = firstMission?.let { mapOf(it.rootThreadId to client.fetchThreadMessages(it.rootThreadId)) }.orEmpty()
            val pendingOutbox = client.fetchPendingOutbox()
            val accountSources = client.refreshAccountSources()
            val tabBindings = client.refreshTabBindings()
            val modelApprovalPolicies = client.fetchModelApprovalPolicies()
            val threadReadGrants = client.refreshThreadReadGrants()
            val updateStatus = client.refreshUpdateStatus()
            val delegationEfficiency = client.fetchDelegationEfficiency()
            val designGates = client.fetchDesignGates()
            val planAdoptions = client.fetchPlanAdoptions()
            val missionRoiSummaries = client.fetchMissionRoiSummaries()
            val pairedDevices = try {
                client.listDevicesPage(null).rows
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Throwable) {
                emptyList()
            }
            val record = client.fetchSnapshotRecord()

            _uiState.update { state ->
                val resolvedTree = if (missionTreeGeneration.get() == bootstrapTreeGen) tree else state.treeNodes
                state.copy(
                    backendMode = client.mode,
                    hasActiveSession = client.hasActiveSession(),
                    isSyncSuspended = client.isSyncSuspended(),
                    connectionError = null,
                    missions = missions,
                    needsYouItems = needsYou,
                    machines = machines,
                    capabilities = capabilities,
                    accounts = accounts,
                    fallbackPolicy = mergeFallbackPolicy(state.fallbackPolicy, policy),
                    treeNodes = resolvedTree,
                    messagesByThread = state.messagesByThread + rootMessages,
                    recoveryLeads = leads,
                    pendingOutbox = pendingOutbox,
                    accountSources = accountSources,
                    modelApprovalPolicies = modelApprovalPolicies,
                    tabBindings = tabBindings,
                    designGates = designGates,
                    designArtifacts = designGates.mapNotNull { it.artifact },
                    planAdoptions = planAdoptions,
                    threadReadGrants = threadReadGrants,
                    updateStatus = updateStatus,
                    delegationEfficiency = delegationEfficiency,
                    missionRoiSummaries = missionRoiSummaries,
                    pairedHosts = pairedHosts,
                    pairedDevices = pairedDevices,
                    staleCollections = record?.staleCollections ?: state.staleCollections,
                    isEnvironmentDisconnected = record?.isOffline ?: state.isEnvironmentDisconnected,
                    lastBridgeError = bootstrapError ?: state.lastBridgeError
                )
            }
            if (batch != null) {
                applyConfirmedRecoveryBatch(batch)
            }
            try {
                flushPendingPushToken()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Throwable) {
                reportBridgeError(error)
            }

            val projectId = firstMission?.project ?: return
            try {
                val docsIndex = client.refreshDocs(projectId)
                val staleDocs = client.refreshStaleDocs(projectId)
                _uiState.update { it.copy(docsIndex = docsIndex, staleDocs = staleDocs) }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Throwable) {
                reportBridgeError(error)
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Throwable) {
            val detail = error.message ?: error::class.simpleName ?: "Bootstrap failed"
            _uiState.update {
                it.copy(
                    backendMode = client.mode,
                    hasActiveSession = client.hasActiveSession(),
                    isEnvironmentDisconnected = true,
                    connectionError = detail,
                    lastBridgeError = detail
                )
            }
        } finally {
            _uiState.update { it.copy(isBootstrapping = false) }
        }
    }

    fun applyConfirmedRecoveryBatch(incoming: RecoveryBatch) {
        _uiState.update { state ->
            val current = state.recoveryBatch
            if (current != null && current.recoveryId == incoming.recoveryId && incoming.revision < current.revision) {
                return@update state
            }
            state.copy(
                recoveryBatch = incoming,
                isRecoveryBannerDismissed = if (incoming.unresolvedCount == 0) false else state.isRecoveryBannerDismissed
            )
        }
    }

    fun mergeRecoveryAttemptResponse(response: ResumeAllResponse) {
        // Never set banner count from remainingUnresolved; merge per-lead outcomes only
        _uiState.update { state ->
            val merged = state.recoveryOutcomesByLead.toMutableMap()
            response.outcomes.forEach { merged[it.leadId] = it }
            state.copy(recoveryOutcomesByLead = merged)
        }
    }

    fun resumeAllUnresolvedLeads() {
        val state = _uiState.value
        val batch = state.recoveryBatch ?: return
        if (state.isResumingRecovery || batch.unresolvedCount <= 0) return

        viewModelScope.launch {
            _uiState.update { it.copy(isResumingRecovery = true) }
            try {
                val eligibleIds = listAllRecoveryLeads(batch.recoveryId)
                    .filter { it.unresolved && it.eligible }
                    .map { it.leadId }
                    .sorted()
                for (group in eligibleIds.chunked(MAX_RECOVERY_GROUP_SIZE)) {
                    val groupKey = "${batch.recoveryId}:${group.joinToString(",")}"
                    val idempotencyKey = recoveryGroupKeys.getOrPut(groupKey) { generateUuidV7() }
                    var page = client.resumeAll(batch.recoveryId, group, idempotencyKey)
                    mergeRecoveryAttemptResponse(page)
                    var outcomePages = 0
                    while (page.pageInfo.hasMore && outcomePages < MAX_RECOVERY_OUTCOME_PAGES) {
                        val nextToken = page.pageInfo.nextPageToken?.takeIf { it.isNotEmpty() } ?: break
                        page = client.listRecoveryOutcomes(batch.recoveryId, idempotencyKey, nextToken)
                        mergeRecoveryAttemptResponse(page)
                        outcomePages += 1
                    }
                    recoveryGroupKeys.remove(groupKey)
                }
                if (eligibleIds.isNotEmpty()) {
                    client.fetchRecoveryBatch()?.let { applyConfirmedRecoveryBatch(it) }
                }
                val refreshedLeads = listAllRecoveryLeads(batch.recoveryId)
                _uiState.update { it.copy(recoveryLeads = refreshedLeads) }
            } catch (cancelled: kotlinx.coroutines.CancellationException) {
                throw cancelled
            } catch (error: Throwable) {
                reportBridgeError(error)
            } finally {
                _uiState.update { it.copy(isResumingRecovery = false) }
            }
        }
    }

    private suspend fun listAllRecoveryLeads(recoveryId: String): List<RecoveryLeadEntry> {
        val leads = mutableListOf<RecoveryLeadEntry>()
        val seenTokens = mutableSetOf<String>()
        var pageToken: String? = null
        do {
            val page = client.listRecoveryLeads(recoveryId, pageToken)
            leads += page.leads
            pageToken = page.pageInfo.nextPageToken?.takeIf { page.pageInfo.hasMore && seenTokens.add(it) }
        } while (pageToken != null)
        return leads
    }

    fun dismissRecoveryBanner() {
        _uiState.update { it.copy(isRecoveryBannerDismissed = true) }
    }

    /** Keeps what the user typed in the slot of the field it was typed in, even when another host is on screen by now. */
    fun updateDraft(token: DraftToken, text: String) {
        _uiState.update { it.copy(drafts = it.drafts.write(token.slot, text)) }
    }

    /** Drops drafts that nobody changed since; closing an editor uses it. */
    fun discardDrafts(tokens: List<DraftToken>) {
        _uiState.update { state -> state.drafts.claim(tokens)?.let { (rest, _) -> state.copy(drafts = rest) } ?: state }
    }

    fun savedDrafts(): Map<DraftSlot, String> = _uiState.value.drafts.savedTexts()

    fun restoreSavedDrafts(texts: Map<DraftSlot, String>) {
        _uiState.update { it.copy(drafts = it.drafts.withSavedTexts(texts)) }
    }

    fun setEnvironmentDisconnected(disconnected: Boolean) {
        (client as? ShadowAkortMobileClient)?.setOffline(disconnected)
        _uiState.update { it.copy(isEnvironmentDisconnected = disconnected) }
    }

    /** Puts a host on screen: its drafts show, and nothing listed by the previous host stays beside them. */
    private fun showHost(envId: String) {
        _uiState.update { state ->
            when (state.composerEnvironmentId) {
                envId -> state.copy(drafts = state.drafts.withFirstHost(envId))
                "" -> state.copy(composerEnvironmentId = envId, drafts = state.drafts.withFirstHost(envId))
                else -> state.copy(
                    composerEnvironmentId = envId,
                    missions = emptyList(),
                    messagesByThread = emptyMap(),
                    treeNodes = emptyList(),
                    needsYouItems = emptyList(),
                    designGates = emptyList(),
                    accountSources = emptyList(),
                    fallbackPolicy = null
                )
            }
        }
    }

    /** Spends the tokens and takes their texts at the tap; null when one is stale or of another host, and then every draft stays where it is. */
    private fun claimDrafts(tokens: List<DraftToken>): List<ComposerDraft>? {
        while (true) {
            val state = _uiState.value
            val stranger = tokens.firstOrNull { it.slot.environmentId != state.composerEnvironmentId }
            if (stranger != null) {
                _uiState.update { it.copy(lastBridgeError = "The text was written for host ${stranger.slot.environmentId} and stays there, because ${it.composerEnvironmentId} is on screen") }
                return null
            }
            // The first tap on this text, or an edit, has spent the token already.
            val (rest, taken) = state.drafts.claim(tokens) ?: return null
            if (_uiState.compareAndSet(state, state.copy(drafts = rest))) return taken
        }
    }

    private fun restoreDrafts(taken: List<ComposerDraft>) {
        _uiState.update { it.copy(drafts = it.drafts.restore(taken)) }
    }

    private fun claimMessage(prompt: DraftToken, title: DraftToken? = null, threadId: String = prompt.slot.key): DraftClaim? {
        if (threadId.isBlank() || _uiState.value.drafts[prompt.slot].text.isBlank()) return null
        val taken = claimDrafts(listOfNotNull(prompt, title)) ?: return null
        val heading = taken.getOrNull(1)?.text?.trim().orEmpty()
        val body = taken.first().text.trim()
        return DraftClaim(
            requestId = client.newRequestId(),
            environmentId = prompt.slot.environmentId,
            threadId = threadId,
            text = if (heading.isEmpty()) body else "$heading: $body",
            taken = taken
        )
    }

    /** Takes the drafts at the tap and hands their trimmed texts to `send`; when it fails or is not accepted, each text goes back to its own slot. */
    private fun submitDrafts(
        vararg tokens: DraftToken,
        afterwards: suspend () -> Unit = {},
        send: suspend (List<String>) -> Boolean
    ) {
        val taken = claimDrafts(tokens.asList()) ?: return
        launchAction {
            try {
                // These calls go to the connected session and do not name a host themselves.
                val connected = client.sessionEnvironmentId()
                check(tokens.all { it.slot.environmentId == connected }) { "The text was written for another host than the connected $connected" }
                check(send(taken.map { it.text.trim() })) { "The host did not accept the text; it is back in its form" }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Throwable) {
                restoreDrafts(taken)
                throw error
            }
            afterwards()
        }
    }

    /** Shows what became of a message that has left the composer. */
    private suspend fun showDelivery(claim: DraftClaim) {
        client.refreshSnapshot()
        val outbox = client.fetchPendingOutbox()
        val messages = client.fetchThreadMessages(claim.threadId)
        _uiState.update { state ->
            val isOnScreen = claim.environmentId == state.composerEnvironmentId
            state.copy(
                pendingOutbox = outbox,
                messagesByThread = if (isOnScreen) state.messagesByThread + (claim.threadId to messages) else state.messagesByThread,
                lastBridgeError = null
            )
        }
    }

    private fun rejectOfflineSend(): Boolean {
        if (!_uiState.value.isEnvironmentDisconnected) return false
        _uiState.update { it.copy(lastBridgeError = "Sending live messages requires an active host connection") }
        return true
    }

    /** False when nothing was taken: the token is stale or the host is not connected. */
    fun sendMessage(token: DraftToken): Boolean = launchSend(claim = { claimMessage(token) })

    /** Sends the form text to a thread of the host the form was filled in for. */
    fun sendNewMission(threadId: String, title: DraftToken, prompt: DraftToken): Boolean =
        launchSend(claim = { claimMessage(prompt, title, threadId) })

    private fun launchSend(claim: () -> DraftClaim?): Boolean {
        if (rejectOfflineSend()) return false
        val claimed = claim() ?: return false
        viewModelScope.launch { sendDraft(claimed) }
        return true
    }

    suspend fun sendMessageAsync(token: DraftToken) {
        if (rejectOfflineSend()) return
        claimMessage(token)?.let { sendDraft(it) }
    }

    /** Only a failed send gives the text back, because after it the message has left the composer. */
    private suspend fun sendDraft(claim: DraftClaim) {
        try {
            val receipt = client.sendMessage(claim.environmentId, claim.threadId, claim.text)
            if (!receipt.isConfirmed) throw BridgeReceiptException("sendMessage", receipt)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Throwable) {
            restoreDrafts(claim.taken)
            reportBridgeError(error)
            return
        }
        try {
            showDelivery(claim)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Throwable) {
            reportBridgeError(error)
        }
    }

    /** Steers without a text of the user. */
    fun steerAgent(agentId: String) {
        if (agentId.isBlank() || rejectOfflineSteer()) return
        launchAction {
            val receipt = client.steerAgent(agentId, "", SteerMethod.SendNow, null, null)
            if (!receipt.isConfirmed) throw BridgeReceiptException("steerAgent", receipt)
            showSteeredAgent(threadId = null)
        }
    }

    fun steerAgent(agentId: String, draft: DraftToken) {
        if (agentId.isBlank() || rejectOfflineSteer()) return
        submitDrafts(draft, afterwards = { showSteeredAgent(draft.slot.key) }) { (text) ->
            val receipt = client.steerAgent(agentId, "", SteerMethod.SendNow, text, null)
            if (!receipt.isConfirmed) throw BridgeReceiptException("steerAgent", receipt)
            true
        }
    }

    private fun rejectOfflineSteer(): Boolean {
        if (!_uiState.value.isEnvironmentDisconnected) return false
        _uiState.update { it.copy(lastBridgeError = "Steering an agent requires an active host connection") }
        return true
    }

    private suspend fun showSteeredAgent(threadId: String?) {
        val environmentId = _uiState.value.composerEnvironmentId
        val missions = client.fetchMissions()
        val activeMissionId = desiredMissionTreeId ?: _uiState.value.treeNodes.firstOrNull()?.missionId
        val tree = activeMissionId?.let { client.fetchTreeNodes(it) }
        val messages = threadId?.let { mapOf(it to client.fetchThreadMessages(it)) }.orEmpty()
        _uiState.update { state ->
            if (state.composerEnvironmentId != environmentId) return@update state
            state.copy(
                missions = missions,
                treeNodes = tree ?: state.treeNodes,
                messagesByThread = state.messagesByThread + messages
            )
        }
    }

    fun stopAgent(agentId: String, turnId: String = "") {
        if (agentId.isBlank()) return
        if (_uiState.value.isEnvironmentDisconnected) {
            _uiState.update { it.copy(lastBridgeError = "Stopping an agent requires an active host connection") }
            return
        }
        launchAction {
            val receipt = client.stopAgent(agentId, turnId)
            if (!receipt.isConfirmed) throw BridgeReceiptException("stopAgent", receipt)
            val missions = client.fetchMissions()
            val activeMissionId = desiredMissionTreeId ?: _uiState.value.treeNodes.firstOrNull()?.missionId
            val tree = activeMissionId?.let { client.fetchTreeNodes(it) }
            _uiState.update { state ->
                state.copy(
                    missions = missions,
                    treeNodes = tree ?: state.treeNodes
                )
            }
        }
    }

    fun pauseMission(missionId: String) {
        if (missionId.isBlank()) return
        if (_uiState.value.isEnvironmentDisconnected) {
            _uiState.update { it.copy(lastBridgeError = "Pausing a mission requires an active host connection") }
            return
        }
        launchAction {
            val receipt = client.pauseMission(missionId)
            if (!receipt.isConfirmed) throw BridgeReceiptException("pauseMission", receipt)
            val missions = client.fetchMissions()
            val tree = if (desiredMissionTreeId == missionId || _uiState.value.treeNodes.firstOrNull()?.missionId == missionId) {
                client.fetchTreeNodes(missionId)
            } else {
                null
            }
            _uiState.update { state ->
                state.copy(
                    missions = missions,
                    treeNodes = tree ?: state.treeNodes
                )
            }
        }
    }

    fun resumeMission(missionId: String) {
        if (missionId.isBlank()) return
        if (_uiState.value.isEnvironmentDisconnected) {
            _uiState.update { it.copy(lastBridgeError = "Resuming a mission requires an active host connection") }
            return
        }
        launchAction {
            val receipt = client.resumeMission(missionId)
            if (!receipt.isConfirmed) throw BridgeReceiptException("resumeMission", receipt)
            val missions = client.fetchMissions()
            val tree = if (desiredMissionTreeId == missionId || _uiState.value.treeNodes.firstOrNull()?.missionId == missionId) {
                client.fetchTreeNodes(missionId)
            } else {
                null
            }
            _uiState.update { state ->
                state.copy(
                    missions = missions,
                    treeNodes = tree ?: state.treeNodes
                )
            }
        }
    }

    /** False when the token is stale and nothing was taken. */
    fun queueMessage(token: DraftToken): Boolean = launchQueue(claimMessage(token))

    fun queueNewMission(threadId: String, title: DraftToken, prompt: DraftToken): Boolean =
        launchQueue(claimMessage(prompt, title, threadId))

    private fun launchQueue(claim: DraftClaim?): Boolean {
        if (claim == null) return false
        viewModelScope.launch { queueDraft(claim) }
        return true
    }

    suspend fun queueMessageAsync(token: DraftToken) {
        claimMessage(token)?.let { queueDraft(it) }
    }

    /** Only a draft that could not be stored gives its text back; a stored one is in the outbox whatever its delivery says. */
    private suspend fun queueDraft(claim: DraftClaim) {
        try {
            withContext(NonCancellable) {
                handoffMutex.withLock {
                    client.queueDraft(claim.environmentId, claim.threadId, claim.text, claim.requestId)
                }
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Throwable) {
            restoreDrafts(claim.taken)
            reportBridgeError(error)
            return
        }
        var failure: Throwable? = null
        try {
            val receipt = client.deliverDraft(claim.environmentId, claim.requestId)
            if (!receipt.isConfirmed) failure = BridgeReceiptException("deliverDraft", receipt)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Throwable) {
            failure = error
        }
        try {
            showDelivery(claim)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Throwable) {
            failure = failure ?: error
        }
        failure?.let { reportBridgeError(it) }
    }

    /** Answers with the user's own words; the options go through [submitNeedsYouAnswer]. */
    fun submitNeedsYouReply(requestId: String, reply: DraftToken) {
        if (rejectOfflineAnswer()) return
        submitDrafts(
            reply,
            afterwards = {
                val needsYou = client.fetchNeedsYou()
                _uiState.update { if (it.composerEnvironmentId == reply.slot.environmentId) it.copy(needsYouItems = needsYou) else it }
            }
        ) { (text) ->
            val item = _uiState.value.needsYouItems.firstOrNull { it.requestId == requestId }
            val receipt = client.answerRequest(requestId, text, optionKeyFor(item, text))
            if (!receipt.isConfirmed) throw BridgeReceiptException("answerRequest", receipt)
            true
        }
    }

    fun submitNeedsYouAnswer(requestId: String, answer: String, optionKey: String? = null) {
        val trimmed = answer.trim()
        if (trimmed.isEmpty()) return
        if (rejectOfflineAnswer()) return
        val shadow = client as? ShadowAkortMobileClient
        if (shadow != null) {
            applyShadowAnswer(shadow, requestId, trimmed, optionKey)
            return
        }
        viewModelScope.launch { submitNeedsYouAnswerAsync(requestId, trimmed, optionKey) }
    }

    suspend fun submitNeedsYouAnswerAsync(requestId: String, answer: String, optionKey: String? = null) {
        val trimmed = answer.trim()
        if (trimmed.isEmpty()) return
        if (rejectOfflineAnswer()) return
        val shadow = client as? ShadowAkortMobileClient
        if (shadow != null) {
            applyShadowAnswer(shadow, requestId, trimmed, optionKey)
            return
        }
        val resolvedOptionKey = resolveOptionKeyOrReportError(requestId, trimmed, optionKey) ?: return
        try {
            val receipt = client.answerRequest(requestId, trimmed, resolvedOptionKey.value)
            if (!receipt.isConfirmed) throw BridgeReceiptException("answerRequest", receipt)
            val needsYou = client.fetchNeedsYou()
            _uiState.update { it.copy(needsYouItems = needsYou, lastBridgeError = null) }
        } catch (cancelled: kotlinx.coroutines.CancellationException) {
            throw cancelled
        } catch (error: Throwable) {
            reportBridgeError(error)
        }
    }

    private fun applyShadowAnswer(
        shadow: ShadowAkortMobileClient,
        requestId: String,
        answer: String,
        optionKey: String?
    ) {
        val resolvedOptionKey = resolveOptionKeyOrReportError(requestId, answer, optionKey) ?: return
        val receipt = shadow.answerLocally(requestId, answer, resolvedOptionKey.value)
        if (!receipt.isConfirmed) {
            reportBridgeError(BridgeReceiptException("answerRequest", receipt))
            return
        }
        _uiState.update { state ->
            state.copy(
                needsYouItems = state.needsYouItems.filterNot { it.requestId == requestId && it.desktopOutcome == null },
                lastBridgeError = null
            )
        }
    }

    private class ResolvedOptionKey(val value: String?)

    private fun resolveOptionKeyOrReportError(
        requestId: String,
        answer: String,
        optionKey: String?
    ): ResolvedOptionKey? {
        val item = _uiState.value.needsYouItems.firstOrNull { it.requestId == requestId }
        val explicitKey = optionKey?.trim()?.takeIf { it.isNotEmpty() }
        if (explicitKey != null) {
            if (item == null || item.options.none { it.id == explicitKey }) {
                _uiState.update { it.copy(lastBridgeError = "Selected option is no longer available") }
                return null
            }
            return ResolvedOptionKey(explicitKey)
        }
        val matched = optionKeyFor(item, answer)
        if (item?.kind == NeedsYouKind.ActionPrompt && matched == null) {
            _uiState.update { it.copy(lastBridgeError = "Action prompts require selecting one of the listed options") }
            return null
        }
        return ResolvedOptionKey(matched)
    }

    private fun rejectOfflineAnswer(): Boolean {
        if (!_uiState.value.isEnvironmentDisconnected) return false
        _uiState.update { it.copy(lastBridgeError = "Answering requests is not allowed while offline") }
        return true
    }

    private fun optionKeyFor(item: NeedsYouItem?, answer: String): String? =
        item?.options?.firstOrNull { it.id == answer || it.label == answer }?.id

    private fun reportBridgeError(error: Throwable) {
        _uiState.update { it.copy(lastBridgeError = error.message ?: error::class.simpleName) }
    }

    fun connectHost(envId: String) {
        launchAction {
            if (!client.connectHost(envId)) throw IllegalStateException("Could not connect to host $envId")
            lastHostPreference?.setLastHostId(envId)
            showHost(envId)
            missionTreeGeneration.incrementAndGet()
            desiredMissionTreeId = null
            missionTreeMutex.withLock { openedMissionTreeId = null }
            recoveryGroupKeys.clear()
            _uiState.update {
                it.copy(
                    backendMode = client.mode,
                    hasActiveSession = client.hasActiveSession(),
                    connectionError = null,
                    fallbackPolicy = null
                )
            }
            subscribeToSnapshots()
            bootstrap()
        }
    }

    fun openMissionTree(missionId: String) {
        val requestGen = missionTreeGeneration.incrementAndGet()
        desiredMissionTreeId = missionId
        viewModelScope.launch {
            try {
                missionTreeMutex.withLock {
                    if (missionTreeGeneration.get() != requestGen) return@withLock
                    val previous = openedMissionTreeId
                    if (previous != null && previous != missionId) {
                        client.closeMissionTree(previous)
                        openedMissionTreeId = null
                    }
                    if (missionTreeGeneration.get() != requestGen) return@withLock
                    if (openedMissionTreeId != missionId) {
                        client.openMissionTree(missionId)
                        openedMissionTreeId = missionId
                    }
                    if (missionTreeGeneration.get() != requestGen) return@withLock
                    val nodes = client.fetchTreeNodes(missionId)
                    if (missionTreeGeneration.get() != requestGen || desiredMissionTreeId != missionId) return@withLock
                    _uiState.update { it.copy(treeNodes = nodes, lastBridgeError = null) }
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Throwable) {
                if (missionTreeGeneration.get() == requestGen) {
                    reportBridgeError(error)
                }
            }
        }
    }

    fun closeMissionTree(missionId: String) {
        if (desiredMissionTreeId == missionId) {
            desiredMissionTreeId = null
            missionTreeGeneration.incrementAndGet()
        }
        launchAction {
            missionTreeMutex.withLock {
                if (openedMissionTreeId == missionId && desiredMissionTreeId != missionId) {
                    client.closeMissionTree(missionId)
                    openedMissionTreeId = null
                }
            }
        }
    }

    fun openThreadTranscript(threadId: String) {
        val requestGen = nextThreadTranscriptGen.incrementAndGet()
        threadTranscriptGenerations[threadId] = requestGen
        viewModelScope.launch {
            try {
                client.openThreadTranscript(threadId)
                val messages = client.fetchThreadMessages(threadId)
                if (threadTranscriptGenerations[threadId] != requestGen) return@launch
                _uiState.update { state ->
                    state.copy(
                        messagesByThread = state.messagesByThread + (threadId to messages),
                        lastBridgeError = null
                    )
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Throwable) {
                if (threadTranscriptGenerations[threadId] == requestGen) {
                    reportBridgeError(error)
                }
            }
        }
    }

    fun closeThreadTranscript(threadId: String) {
        threadTranscriptGenerations[threadId] = nextThreadTranscriptGen.incrementAndGet()
        launchAction { client.closeThreadTranscript(threadId) }
    }

    fun revokeDevice(deviceId: String) {
        if (deviceId.isBlank()) return
        launchAction {
            val receipt = client.revokeDevice(deviceId)
            if (!receipt.isConfirmed) throw BridgeReceiptException("revokeDevice", receipt)
            val devices = client.listDevicesPage(null).rows
            _uiState.update { it.copy(pairedDevices = devices) }
        }
    }

    fun refreshPairedDevices(pageToken: String? = null) {
        launchAction {
            val page = client.listDevicesPage(pageToken)
            _uiState.update { it.copy(pairedDevices = page.rows) }
        }
    }

    fun registerPushToken(token: String, privacy: PushPrivacy = PushPrivacy.Generic) {
        val trimmed = token.trim()
        if (trimmed.isEmpty()) return
        pendingPushRegistration = trimmed to privacy
        if (!client.hasActiveSession()) return
        launchAction { flushPendingPushToken() }
    }

    private suspend fun flushPendingPushToken() {
        val pending = pendingPushRegistration ?: return
        if (!client.hasActiveSession()) return
        val (token, privacy) = pending
        val receipt = client.registerPushToken(token, privacy)
        if (!receipt.isConfirmed) throw BridgeReceiptException("registerPushToken", receipt)
        if (pendingPushRegistration == pending) {
            pendingPushRegistration = null
        }
        _uiState.update { it.copy(registeredPushToken = token) }
    }

    fun unregisterPushToken() {
        pendingPushRegistration = null
        if (!client.hasActiveSession()) {
            _uiState.update { it.copy(registeredPushToken = null) }
            return
        }
        launchAction {
            val receipt = client.unregisterPushToken()
            if (!receipt.isConfirmed) throw BridgeReceiptException("unregisterPushToken", receipt)
            _uiState.update { it.copy(registeredPushToken = null) }
        }
    }

    fun suspendSync() {
        viewModelScope.launch {
            try {
                if (client.hasActiveSession()) {
                    client.suspendSync()
                }
                _uiState.update { it.copy(isSyncSuspended = client.isSyncSuspended()) }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Throwable) {
                reportBridgeError(error)
            }
        }
    }

    fun resumeSync() {
        viewModelScope.launch {
            try {
                if (client.hasActiveSession()) {
                    client.resumeSync()
                    refreshFromSnapshot()
                }
                _uiState.update { it.copy(isSyncSuspended = client.isSyncSuspended()) }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Throwable) {
                reportBridgeError(error)
            }
        }
    }

    fun isSyncSuspended(): Boolean = client.isSyncSuspended()

    fun handleDeepLink(url: String): Boolean {
        val target = try {
            UniFfiBridgeAdapter.parseDeepLink(url)
        } catch (error: Throwable) {
            reportBridgeError(error)
            return false
        }
        val targetEnvId = when (target) {
            is MobileDeepLinkTarget.Mission -> target.environmentId
            is MobileDeepLinkTarget.Thread -> target.environmentId
            is MobileDeepLinkTarget.NeedsYou -> target.environmentId
            is MobileDeepLinkTarget.Pr -> target.environmentId
            is MobileDeepLinkTarget.Doc -> target.environmentId
        }
        _uiState.update { state ->
            state.copy(
                pendingDeepLink = target,
                activeDeepLinkPrId = if (target is MobileDeepLinkTarget.Pr) target.prId else state.activeDeepLinkPrId,
                activeDeepLinkDoc = if (target is MobileDeepLinkTarget.Doc) target else state.activeDeepLinkDoc,
                lastBridgeError = null
            )
        }
        val currentEnvId = _uiState.value.machines.firstOrNull { it.isCurrent }?.id
        if (!targetEnvId.isNullOrBlank() && targetEnvId != currentEnvId && _uiState.value.pairedHosts.any { it.envId == targetEnvId }) {
            connectHost(targetEnvId)
        }
        return true
    }

    fun consumePendingDeepLink() {
        _uiState.update { it.copy(pendingDeepLink = null) }
    }

    fun clearActiveDeepLinkPr() {
        _uiState.update { it.copy(activeDeepLinkPrId = null) }
    }

    fun clearActiveDeepLinkDoc() {
        _uiState.update { it.copy(activeDeepLinkDoc = null) }
    }

    suspend fun listTranscriptPage(
        threadId: String,
        pageToken: String? = null,
        afterOrdinal: Long? = null,
        tail: Int? = null,
        maxTokens: Int? = null,
        maxItems: Int? = null
    ): TranscriptPageRecord = bridgeRead {
        client.listTranscriptPage(threadId, pageToken, afterOrdinal, tail, maxTokens, maxItems)
    } ?: TranscriptPageRecord(emptyList(), PageInfo(null, false), truncated = false, nextAfterOrdinal = null)

    suspend fun listMissionsPage(projectId: String? = null, pageToken: String? = null): CursorPage<MissionRow> =
        bridgeRead { client.listMissionsPage(projectId, pageToken) } ?: CursorPage(emptyList(), PageInfo(null, false))

    suspend fun listRequestsPage(missionId: String? = null, pageToken: String? = null): CursorPage<NeedsYouItem> =
        bridgeRead { client.listRequestsPage(missionId, pageToken) } ?: CursorPage(emptyList(), PageInfo(null, false))

    suspend fun listDevicesPage(pageToken: String? = null): CursorPage<MobilePairedDevice> =
        bridgeRead { client.listDevicesPage(pageToken) } ?: CursorPage(emptyList(), PageInfo(null, false))

    suspend fun listMarkersPage(threadId: String, pageToken: String? = null): CursorPage<MobileMarker> =
        bridgeRead { client.listMarkersPage(threadId, pageToken) } ?: CursorPage(emptyList(), PageInfo(null, false))

    suspend fun docsForFiles(projectId: String, paths: List<String>): DocsForFilesRecord =
        bridgeRead { client.docsForFiles(projectId, paths) } ?: DocsForFilesRecord(emptyList(), truncated = false)

    fun markDocVerified(projectId: String, docId: String, commit: String) {
        launchAction {
            if (client.markDocVerified(projectId, docId, commit)) {
                val docs = client.refreshDocs(projectId)
                val stale = client.refreshStaleDocs(projectId)
                _uiState.update { it.copy(docsIndex = docs, staleDocs = stale) }
            }
        }
    }

    fun upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: Long) {
        launchAction {
            val receipt = client.upsertDoc(projectId, relPath, markdown, expectedRevision)
            if (!receipt.isConfirmed) throw BridgeReceiptException("upsertDoc", receipt)
            val docs = client.refreshDocs(projectId)
            val stale = client.refreshStaleDocs(projectId)
            _uiState.update { it.copy(docsIndex = docs, staleDocs = stale) }
        }
    }

    fun rebuildDocsIndex(projectId: String) {
        launchAction {
            if (client.rebuildDocsIndex(projectId)) {
                val docs = client.refreshDocs(projectId)
                val stale = client.refreshStaleDocs(projectId)
                _uiState.update { it.copy(docsIndex = docs, staleDocs = stale) }
            }
        }
    }

    fun openThreadQueue(threadId: String) {
        launchAction {
            client.openThreadQueue(threadId)
            val outbox = client.fetchPendingOutbox()
            _uiState.update { it.copy(pendingOutbox = outbox) }
        }
    }

    fun closeThreadQueue(threadId: String) {
        launchAction { client.closeThreadQueue(threadId) }
    }

    fun refreshHarnessCapabilities(harnessKey: String) {
        launchAction {
            val fields = client.refreshHarnessCapabilities(harnessKey)
            _uiState.update { state ->
                state.copy(capabilities = state.capabilities.map { if (it.id == harnessKey) it.copy(fields = fields) else it })
            }
        }
    }

    fun refreshAccountSources() {
        launchAction {
            val sources = client.refreshAccountSources()
            _uiState.update { it.copy(accountSources = sources) }
        }
    }

    /** `build` turns the texts of `fields`, in their order, into the source; one without an id is new. */
    fun saveAccountSource(fields: List<DraftToken>, build: (List<String>) -> AccountSourceInput) {
        submitDrafts(*fields.toTypedArray()) { texts ->
            val input = build(texts)
            val saved = if (input.id == null) client.addAccountSource(input) else client.updateAccountSource(input)
            if (saved != null) {
                _uiState.update { state ->
                    val others = state.accountSources
                    state.copy(accountSources = if (others.any { it.id == saved.id }) others.map { if (it.id == saved.id) saved else it } else others + saved)
                }
            }
            saved != null
        }
    }

    fun setAccountSourceEnabled(sourceId: String, enabled: Boolean) {
        launchAction {
            val updated = client.setAccountSourceEnabled(sourceId, enabled)
                ?: throw IllegalStateException("Account source $sourceId was not ${if (enabled) "enabled" else "disabled"}")
            _uiState.update { state ->
                state.copy(accountSources = state.accountSources.map { if (it.id == updated.id) updated else it })
            }
        }
    }

    fun removeAccountSource(sourceId: String) {
        launchAction {
            val removed = client.removeAccountSource(sourceId)
            val sources = client.refreshAccountSources()
            _uiState.update { it.copy(accountSources = sources) }
            if (!removed) throw IllegalStateException("Removal of account source $sourceId was not confirmed")
        }
    }

    fun reorderAccountSources(harnessKey: String, sourceIds: List<String>) {
        launchAction {
            val reordered = client.reorderAccountSources(harnessKey, sourceIds)
            if (reordered.isNotEmpty()) {
                _uiState.update { state ->
                    val others = state.accountSources.filterNot { it.harnessKey == harnessKey }
                    state.copy(accountSources = others + reordered)
                }
            }
        }
    }

    fun approveModel(requestId: String, binding: ModelApprovalBindingRecord) {
        launchAction {
            if (client.approveModel(requestId, binding)) {
                _uiState.update { state ->
                    state.copy(needsYouItems = state.needsYouItems.filterNot { it.requestId == requestId && it.desktopOutcome == null })
                }
            }
        }
    }

    fun denyModel(requestId: String) {
        launchAction {
            if (client.denyModel(requestId)) {
                _uiState.update { state ->
                    state.copy(needsYouItems = state.needsYouItems.filterNot { it.requestId == requestId && it.desktopOutcome == null })
                }
            }
        }
    }

    suspend fun fetchModelApprovalPolicy(roleKey: String, modelKey: String): ModelApprovalPolicyRecord? {
        val policy = bridgeRead { client.fetchModelApprovalPolicy(roleKey, modelKey) } ?: return null
        _uiState.update { state ->
            val existing = state.modelApprovalPolicies.filterNot { it.roleKey == policy.roleKey && it.modelKey == policy.modelKey }
            state.copy(modelApprovalPolicies = existing + policy)
        }
        return policy
    }

    private suspend fun <T> bridgeRead(block: suspend () -> T): T? = try {
        block()
    } catch (cancelled: kotlinx.coroutines.CancellationException) {
        throw cancelled
    } catch (error: Throwable) {
        reportBridgeError(error)
        null
    }

    fun saveModelApprovalPolicy(policy: ModelApprovalPolicyRecord) {
        launchAction {
            val saved = client.saveModelApprovalPolicy(policy)
            _uiState.update { state ->
                val existing = state.modelApprovalPolicies.filterNot { it.roleKey == saved.roleKey && it.modelKey == saved.modelKey }
                state.copy(modelApprovalPolicies = existing + saved)
            }
        }
    }

    fun answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision) {
        launchAction {
            if (client.answerBrowserOriginApproval(requestId, decision)) {
                _uiState.update { state ->
                    state.copy(needsYouItems = state.needsYouItems.filterNot { it.requestId == requestId && it.desktopOutcome == null })
                }
            }
        }
    }

    fun refreshTabBindings() {
        launchAction {
            val bindings = client.refreshTabBindings()
            _uiState.update { it.copy(tabBindings = bindings) }
        }
    }

    suspend fun fetchArtifact(artifactId: String, expectedSha256: String, maxBytes: Long? = null): Result<ArtifactBytesResult> {
        if (maxBytes != null && (maxBytes <= 0L || maxBytes > MAX_MOBILE_ARTIFACT_BYTES)) {
            return Result.failure(IllegalArgumentException("maxBytes must be in 1..$MAX_MOBILE_ARTIFACT_BYTES"))
        }
        val effectiveMax = minOf(maxBytes ?: MAX_MOBILE_ARTIFACT_BYTES, MAX_MOBILE_ARTIFACT_BYTES)
        val result = try {
            client.fetchArtifact(artifactId, expectedSha256, effectiveMax)
        } catch (cancelled: kotlinx.coroutines.CancellationException) {
            throw cancelled
        } catch (error: Throwable) {
            Result.failure(error)
        }
        return result.mapCatching { artifact ->
            if (artifact.totalBytes > MAX_MOBILE_ARTIFACT_BYTES || artifact.bytes.size.toLong() > effectiveMax) {
                throw IllegalArgumentException("Artifact exceeds max bytes")
            }
            if (!artifact.sha256.equals(expectedSha256, ignoreCase = true)) {
                throw IllegalStateException("Artifact digest mismatch")
            }
            artifact
        }
    }

    fun latestHandoff(threadId: String): HandoffNoticeRecord? =
        _uiState.value.messagesByThread[threadId].orEmpty().mapNotNull { it.handoff }.lastOrNull()

    suspend fun fetchLatestHandoff(threadId: String): HandoffNoticeRecord? =
        latestHandoff(threadId) ?: bridgeRead { client.latestHandoff(threadId) }

    fun switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy) {
        launchAction { client.switchAgentRoute(agentId, target, applyTiming, contextPolicy) }
    }

    fun restartAgent(agentId: String, contextPolicy: ContextPolicy) {
        launchAction { client.restartAgent(agentId, contextPolicy) }
    }

    fun failbackAgent(agentId: String, pinGeneration: Long) {
        launchAction { client.failbackAgent(agentId, pinGeneration) }
    }

    fun handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: Long) {
        launchAction { client.handoffMission(missionId, destinationEnvironmentId, checkpoint, handoffFence) }
    }

    fun refreshDesignGate(nodeId: String) {
        launchAction {
            val gate = client.refreshDesignGate(nodeId) ?: return@launchAction
            _uiState.update { state ->
                val gates = state.designGates.filterNot { it.nodeId == gate.nodeId } + gate
                val artifacts = state.designArtifacts.filterNot { it.nodeId == gate.nodeId } + listOfNotNull(gate.artifact)
                state.copy(designGates = gates, designArtifacts = artifacts)
            }
        }
    }

    fun approveDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, contentDigest: String) {
        launchAction {
            if (client.approveDesign(nodeId, reviewedStructuralRevision, artifactRevision, contentDigest)) {
                refreshDesignGateInternal(nodeId)
            }
        }
    }

    fun reviseDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, feedback: DraftToken) {
        submitDrafts(feedback, afterwards = { refreshDesignGateInternal(nodeId) }) { (text) ->
            client.reviseDesign(nodeId, reviewedStructuralRevision, artifactRevision, text)
        }
    }

    fun waiveDesignGate(nodeId: String, reviewedStructuralRevision: Long, reason: DraftToken) {
        submitDrafts(reason, afterwards = { refreshDesignGateInternal(nodeId) }) { (text) ->
            client.waiveDesignGate(nodeId, reviewedStructuralRevision, text)
        }
    }

    private suspend fun refreshDesignGateInternal(nodeId: String) {
        val gate = client.refreshDesignGate(nodeId) ?: return
        _uiState.update { state ->
            val gates = state.designGates.filterNot { it.nodeId == gate.nodeId } + gate
            val artifacts = state.designArtifacts.filterNot { it.nodeId == gate.nodeId } + listOfNotNull(gate.artifact)
            state.copy(designGates = gates, designArtifacts = artifacts)
        }
    }

    fun adoptAgent(nodeId: String, agentId: String) {
        launchAction { adoptAndShow(nodeId, agentId) }
    }

    fun adoptTypedAgent(node: DraftToken, agent: DraftToken) {
        submitDrafts(node, agent) { (nodeId, agentId) -> adoptAndShow(nodeId, agentId) }
    }

    private suspend fun adoptAndShow(nodeId: String, agentId: String): Boolean {
        if (!client.adoptAgent(nodeId, agentId)) return false
        _uiState.update { state ->
            if (state.planAdoptions.any { it.nodeId == nodeId && it.agentId == agentId }) state
            else state.copy(planAdoptions = state.planAdoptions + PlanAdoptionRecord(agentId, nodeId, adoptedAtSha = "a3c9f21"))
        }
        return true
    }

    suspend fun inspectLane(nodeId: String): LaneInspectionRecord? {
        val inspection = bridgeRead { client.inspectLane(nodeId) } ?: return null
        val adoption = inspection.adoption
        if (adoption != null) {
            _uiState.update { state ->
                state.copy(planAdoptions = state.planAdoptions.filterNot { it.nodeId == adoption.nodeId && it.agentId == adoption.agentId } + adoption)
            }
        }
        return inspection
    }

    fun refreshThreadReadGrants() {
        launchAction {
            val grants = client.refreshThreadReadGrants()
            _uiState.update { it.copy(threadReadGrants = grants) }
        }
    }

    fun createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind) {
        launchAction {
            if (client.createThreadReadGrant(threadId, granteeId, granteeKind)) showThreadReadGrants()
        }
    }

    fun createTypedThreadReadGrant(thread: DraftToken, grantee: DraftToken, granteeKind: ThreadReadGranteeKind) {
        submitDrafts(thread, grantee, afterwards = { showThreadReadGrants() }) { (threadId, granteeId) ->
            client.createThreadReadGrant(threadId, granteeId, granteeKind)
        }
    }

    private suspend fun showThreadReadGrants() {
        val grants = client.refreshThreadReadGrants()
        _uiState.update { it.copy(threadReadGrants = grants) }
    }

    fun revokeThreadReadGrant(grantId: String) {
        launchAction {
            if (client.revokeThreadReadGrant(grantId)) {
                val grants = client.refreshThreadReadGrants()
                _uiState.update { it.copy(threadReadGrants = grants) }
            }
        }
    }

    fun refreshMissionRoi(missionId: String) {
        launchAction {
            val summary = client.refreshMissionRoi(missionId) ?: return@launchAction
            _uiState.update { state ->
                state.copy(missionRoiSummaries = state.missionRoiSummaries + (missionId to summary))
            }
        }
    }

    fun refreshDocs(projectId: String, kind: DocKind? = null) {
        launchAction {
            val docs = client.refreshDocs(projectId, kind)
            _uiState.update { it.copy(docsIndex = docs) }
        }
    }

    suspend fun searchDocs(projectId: String, query: String, kind: DocKind? = null): List<DocSectionHitRecord> =
        bridgeRead { client.searchDocs(projectId, query, kind) }.orEmpty()

    suspend fun readDoc(projectId: String, docId: String, tocOnly: Boolean = false, section: String? = null): DocReadResultRecord? =
        bridgeRead { client.readDoc(projectId, docId, tocOnly, section) }

    fun refreshStaleDocs(projectId: String) {
        launchAction {
            val stale = client.refreshStaleDocs(projectId)
            _uiState.update { it.copy(staleDocs = stale) }
        }
    }

    fun refreshUpdateStatus() {
        launchAction {
            val status = client.refreshUpdateStatus() ?: return@launchAction
            _uiState.update { it.copy(updateStatus = status) }
        }
    }

    fun checkForUpdate(manifestUrl: String? = null) {
        launchAction {
            val status = client.checkForUpdate(manifestUrl)
            if (status != null) {
                _uiState.update { it.copy(updateStatus = status, lastBridgeError = null) }
            }
        }
    }

    fun stageUpdate(version: String) {
        launchAction {
            val status = client.stageUpdate(version)
            if (status != null) {
                _uiState.update { it.copy(updateStatus = status, lastBridgeError = null) }
            }
        }
    }

    fun applyUpdate(version: String, target: UpdateApplyTarget?, drainMode: UpdateDrainMode?, graceSecs: Int?) {
        launchAction {
            val status = client.applyUpdate(version, target, drainMode, graceSecs)
            if (status != null) {
                _uiState.update { it.copy(updateStatus = status, lastBridgeError = null) }
            }
        }
    }

    fun cancelUpdate(version: String? = null) {
        launchAction {
            val status = client.cancelUpdate(version)
            if (status != null) {
                _uiState.update { it.copy(updateStatus = status, lastBridgeError = null) }
            }
        }
    }

    fun saveUpdatePolicy(policy: UpdatePolicyRecord) {
        launchAction {
            val status = client.saveUpdatePolicy(policy)
            if (status != null) {
                _uiState.update { it.copy(updateStatus = status, lastBridgeError = null) }
            }
        }
    }

    fun cancelOutboxEntry(clientRequestId: String) {
        launchAction {
            val cancelled = withOutboxReloadOnError { client.cancelOutboxEntry(clientRequestId) }
            reloadPendingOutbox()
            if (!cancelled) throw IllegalStateException("Outbox entry $clientRequestId could not be cancelled")
        }
    }

    fun editOutboxEntry(clientRequestId: String, newBody: DraftToken) {
        submitDrafts(newBody, afterwards = { reloadPendingOutbox() }) { (body) ->
            val edited = withOutboxReloadOnError { client.editOutboxEntry(clientRequestId, body) }
            if (edited == null) reloadPendingOutbox()
            checkNotNull(edited) { "Outbox entry $clientRequestId could not be edited" }
            true
        }
    }

    private suspend fun reloadPendingOutbox() {
        val outbox = client.fetchPendingOutbox()
        _uiState.update { it.copy(pendingOutbox = outbox) }
    }

    private suspend fun <T> withOutboxReloadOnError(block: suspend () -> T): T = try {
        block()
    } catch (cancelled: kotlinx.coroutines.CancellationException) {
        throw cancelled
    } catch (error: Throwable) {
        try {
            reloadPendingOutbox()
        } catch (cancelled: kotlinx.coroutines.CancellationException) {
            throw cancelled
        } catch (reloadError: Throwable) {
            error.addSuppressed(reloadError)
        }
        throw error
    }

    fun flushOutbox() {
        launchAction {
            if (_uiState.value.isEnvironmentDisconnected) return@launchAction
            client.flushOutbox()
            val outbox = client.fetchPendingOutbox()
            _uiState.update { state -> state.copy(pendingOutbox = outbox) }
        }
    }

    fun refreshPairedHosts() {
        launchAction {
            val hosts = client.fetchPairedHosts()
            _uiState.update { it.copy(pairedHosts = hosts) }
        }
    }

    fun beginPairingQr(qrText: String, address: String) {
        launchAction {
            val pending = client.beginPairingQr(qrText, address)
            if (pending != null) {
                _uiState.update { it.copy(pendingPairing = pending, lastBridgeError = null) }
            }
        }
    }

    fun beginPairingTyped(address: String, code: String) {
        launchAction {
            val pending = client.beginPairingTyped(address, code)
            if (pending != null) {
                _uiState.update { it.copy(pendingPairing = pending, lastBridgeError = null) }
            }
        }
    }

    fun confirmPairing(pendingId: String) {
        launchAction {
            val host = client.confirmPairing(pendingId)
            if (host != null) {
                _uiState.update { state ->
                    state.copy(
                        pairedHosts = state.pairedHosts.filterNot { it.envId == host.envId } + host,
                        pendingPairing = null,
                        lastBridgeError = null
                    )
                }
                if (!client.hasActiveSession()) connectHost(host.envId)
            }
        }
    }

    fun rejectPairing(pendingId: String) {
        launchAction {
            if (client.rejectPairing(pendingId)) {
                _uiState.update { it.copy(pendingPairing = null) }
            }
        }
    }

    fun forgetHost(envId: String) {
        launchAction {
            if (client.forgetHost(envId)) {
                _uiState.update { state ->
                    state.copy(
                        pairedHosts = state.pairedHosts.filterNot { it.envId == envId },
                        drafts = state.drafts.withoutHost(envId)
                    )
                }
            }
        }
    }

    fun enableCoordination(envId: String, coordinationUrl: String) {
        launchAction {
            val modes = client.enableCoordination(envId, coordinationUrl) ?: return@launchAction
            applyHostModes(envId, modes)
        }
    }

    fun disableCoordination(envId: String) {
        launchAction {
            val modes = client.disableCoordination(envId) ?: return@launchAction
            applyHostModes(envId, modes)
        }
    }

    fun enableDirectPublic(envId: String, endpoint: String, allowedCidrs: List<String>, riskAcknowledged: Boolean) {
        launchAction {
            val modes = client.enableDirectPublic(envId, endpoint, allowedCidrs, riskAcknowledged) ?: return@launchAction
            applyHostModes(envId, modes)
        }
    }

    fun disableDirectPublic(envId: String) {
        launchAction {
            val modes = client.disableDirectPublic(envId) ?: return@launchAction
            applyHostModes(envId, modes)
        }
    }

    fun setRouteOrder(envId: String, order: List<RouteMode>) {
        launchAction {
            val modes = client.setRouteOrder(envId, order) ?: return@launchAction
            applyHostModes(envId, modes)
        }
    }

    fun discardRetiredIntents(envId: String, clientRequestIds: List<String>) {
        if (clientRequestIds.isEmpty()) return
        launchAction {
            client.discardRetiredIntents(envId, clientRequestIds)
            val hosts = client.fetchPairedHosts()
            _uiState.update { it.copy(pairedHosts = hosts) }
        }
    }

    suspend fun fetchRetiredIntents(envId: String): Result<List<PendingOutboxItem>> = try {
        Result.success(client.fetchRetiredIntents(envId))
    } catch (cancelled: kotlinx.coroutines.CancellationException) {
        throw cancelled
    } catch (error: Throwable) {
        reportBridgeError(error)
        Result.failure(error)
    }

    private fun applyHostModes(envId: String, modes: HostModesRecord) {
        _uiState.update { state ->
            state.copy(pairedHosts = state.pairedHosts.map { host -> if (host.envId == envId) host.copy(modes = modes) else host })
        }
    }

    private fun launchAction(block: suspend () -> Unit) {
        viewModelScope.launch {
            try {
                block()
                _uiState.update { it.copy(lastBridgeError = null) }
            } catch (cancelled: kotlinx.coroutines.CancellationException) {
                throw cancelled
            } catch (error: Throwable) {
                _uiState.update { it.copy(lastBridgeError = error.message ?: error::class.simpleName) }
            }
        }
    }

    fun updateAccountStatus(
        harnessId: String,
        accountId: String,
        status: AccountLifecycleStatus,
        drainPolicy: AccountDrainPolicy
    ) {
        viewModelScope.launch {
            val updated = client.setAccountStatus(
                SetAccountStatusRequest(
                    harnessId = harnessId,
                    accountId = accountId,
                    status = status,
                    drainPolicy = drainPolicy,
                    idempotencyKey = UUID.randomUUID().toString()
                )
            )
            if (updated != null) {
                _uiState.update { state ->
                    state.copy(accounts = state.accounts.map { if (it.id == updated.id) updated else it })
                }
            }
        }
    }

    fun saveFallbackPolicy(policy: FallbackPolicy) {
        launchAction {
            val saved = client.setFallbackPolicy(policy)
            _uiState.update { it.copy(fallbackPolicy = saved) }
        }
    }

    /** Saves the policy with the delay the user typed; an empty text turns that trigger off. */
    fun saveFallbackPolicy(policy: FallbackPolicy, outageSecs: DraftToken) {
        submitDrafts(outageSecs) { (secs) ->
            val saved = client.setFallbackPolicy(policy.copy(onProviderOutageAfterSecs = secs.toIntOrNull()))
            _uiState.update { it.copy(fallbackPolicy = saved) }
            true
        }
    }
}

data class FfiSnapshotRecord(
    val revision: Long,
    val environmentId: String,
    val isOffline: Boolean,
    val missions: List<MissionRow>,
    val needsYou: List<NeedsYouItem>,
    val recoveryBanner: RecoveryBatch?,
    val accounts: List<AccountRecord>,
    val fallbackPolicy: FallbackPolicy?,
    val accountSources: List<AccountSourceRecord>,
    val modelApprovalPolicies: List<ModelApprovalPolicyRecord>,
    val designGates: List<DesignGateRecord>,
    val designArtifacts: List<DesignArtifactRecord>,
    val planAdoptions: List<PlanAdoptionRecord>,
    val threadReadGrants: List<ThreadReadGrantRecord>,
    val tabBindings: List<BrowserTabBindingRecord>,
    val updateStatus: UpdateStatusRecord?,
    val missionRoiSummaries: Map<String, MissionRoiSummaryRecord>,
    val delegationEfficiency: DelegationEfficiencyRecord?,
    val staleCollections: Set<String>,
    val outboxError: String?
)

interface FfiSessionBridge {
    val mode: BackendMode
    fun hasActiveSession(): Boolean = true
    fun close()
    fun subscribe(observer: (FfiSnapshotRecord) -> Unit): Long
    fun unsubscribe(subscriptionId: Long)

    suspend fun snapshot(): FfiSnapshotRecord
    suspend fun refreshSnapshot()
    fun sessionEnvironmentId(): String
    fun newRequestId(): String
    suspend fun queueDraft(environmentId: String, threadId: String, text: String, clientRequestId: String)
    suspend fun deliverDraft(environmentId: String, clientRequestId: String): ReceiptRecord
    suspend fun answerRequest(requestId: String, answer: String, optionKey: String? = null): ReceiptRecord
    suspend fun fetchPendingOutbox(): List<PendingOutboxItem>
    suspend fun fetchDesignGates(): List<DesignGateRecord>
    suspend fun fetchPlanAdoptions(): List<PlanAdoptionRecord>
    suspend fun fetchMissionRoiSummaries(): Map<String, MissionRoiSummaryRecord>
    suspend fun openMissionTree(missionId: String)
    suspend fun closeMissionTree(missionId: String)
    suspend fun openThreadTranscript(threadId: String)
    suspend fun closeThreadTranscript(threadId: String)
    suspend fun openThreadQueue(threadId: String)
    suspend fun closeThreadQueue(threadId: String)
    suspend fun refreshHarnessCapabilities(harnessKey: String): List<CapabilitySupport>
    suspend fun fetchMissions(): List<MissionRow>
    suspend fun fetchThreadMessages(threadId: String): List<ThreadMessage>
    suspend fun fetchTreeNodes(missionId: String): List<TreeNodeRow>
    suspend fun fetchNeedsYou(): List<NeedsYouItem>
    suspend fun fetchMachines(): List<SovereignMachine>
    suspend fun fetchCapabilities(): List<HarnessCapabilityRow>
    suspend fun fetchAccounts(): List<AccountRecord>
    suspend fun fetchFallbackPolicy(): FallbackPolicy
    suspend fun fetchRecoveryBatch(): RecoveryBatch?
    suspend fun listRecoveryLeads(recoveryId: String, pageToken: String?): RecoveryLeadPage
    suspend fun resumeAll(recoveryId: String, leadIds: List<String>, idempotencyKey: String): ResumeAllResponse
    suspend fun listRecoveryOutcomes(recoveryId: String, idempotencyKey: String, pageToken: String?): ResumeAllResponse
    suspend fun setAccountStatus(request: SetAccountStatusRequest): AccountRecord?
    suspend fun setFallbackPolicy(policy: FallbackPolicy): FallbackPolicy

    suspend fun refreshAccountSources(): List<AccountSourceRecord> = emptyList()
    suspend fun addAccountSource(input: AccountSourceInput): AccountSourceRecord? = null
    suspend fun updateAccountSource(input: AccountSourceInput): AccountSourceRecord? = null
    suspend fun setAccountSourceEnabled(sourceId: String, enabled: Boolean): AccountSourceRecord? = null
    suspend fun removeAccountSource(sourceId: String): Boolean = false
    suspend fun reorderAccountSources(harnessKey: String, sourceIds: List<String>): List<AccountSourceRecord> = emptyList()

    suspend fun approveModel(requestId: String, binding: ModelApprovalBindingRecord): Boolean = false
    suspend fun denyModel(requestId: String): Boolean = false
    suspend fun fetchModelApprovalPolicy(roleKey: String, modelKey: String): ModelApprovalPolicyRecord? = null
    suspend fun fetchModelApprovalPolicies(): List<ModelApprovalPolicyRecord> = emptyList()
    suspend fun saveModelApprovalPolicy(policy: ModelApprovalPolicyRecord): ModelApprovalPolicyRecord = policy
    suspend fun answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision): Boolean = false
    suspend fun refreshTabBindings(): List<BrowserTabBindingRecord> = emptyList()

    suspend fun fetchArtifact(artifactId: String, expectedSha256: String, maxBytes: Long? = null): Result<ArtifactBytesResult> =
        Result.failure(IllegalStateException("fetchArtifact is not implemented"))
    suspend fun latestHandoff(threadId: String): HandoffNoticeRecord? = null
    suspend fun switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy): Boolean = false
    suspend fun restartAgent(agentId: String, contextPolicy: ContextPolicy): Boolean = false
    suspend fun failbackAgent(agentId: String, pinGeneration: Long): Boolean = false
    suspend fun handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: Long): Boolean = false

    suspend fun refreshDesignGate(nodeId: String): DesignGateRecord? = null
    suspend fun approveDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, contentDigest: String): Boolean = false
    suspend fun reviseDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, feedback: String): Boolean = false
    suspend fun waiveDesignGate(nodeId: String, reviewedStructuralRevision: Long, reason: String): Boolean = false

    suspend fun adoptAgent(nodeId: String, agentId: String): Boolean = false
    suspend fun inspectLane(nodeId: String): LaneInspectionRecord? = null
    suspend fun refreshThreadReadGrants(): List<ThreadReadGrantRecord> = emptyList()
    suspend fun createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind): Boolean = false
    suspend fun revokeThreadReadGrant(grantId: String): Boolean = false

    suspend fun refreshMissionRoi(missionId: String): MissionRoiSummaryRecord? = null
    suspend fun fetchDelegationEfficiency(): DelegationEfficiencyRecord? = null

    suspend fun refreshDocs(projectId: String, kind: DocKind? = null): List<DocMetaRecord> = emptyList()
    suspend fun searchDocs(projectId: String, query: String, kind: DocKind? = null): List<DocSectionHitRecord> = emptyList()
    suspend fun readDoc(projectId: String, docId: String, tocOnly: Boolean = false, section: String? = null): DocReadResultRecord? = null
    suspend fun refreshStaleDocs(projectId: String): List<DocMetaRecord> = emptyList()

    suspend fun refreshUpdateStatus(): UpdateStatusRecord? = null
    suspend fun checkForUpdate(manifestUrl: String? = null): UpdateStatusRecord? = null
    suspend fun stageUpdate(version: String): UpdateStatusRecord? = null
    suspend fun applyUpdate(version: String, target: UpdateApplyTarget?, drainMode: UpdateDrainMode?, graceSecs: Int?): UpdateStatusRecord? = null
    suspend fun cancelUpdate(version: String? = null): UpdateStatusRecord? = null
    suspend fun saveUpdatePolicy(policy: UpdatePolicyRecord): UpdateStatusRecord? = null

    suspend fun cancelOutboxEntry(clientRequestId: String): Boolean = false
    suspend fun editOutboxEntry(clientRequestId: String, newBody: String): PendingOutboxItem? = null
    suspend fun flushOutbox(): List<PendingOutboxItem> = emptyList()

    suspend fun sendMessage(environmentId: String, threadId: String, text: String): ReceiptRecord =
        throw UnsupportedOperationException("sendMessage is not implemented")
    suspend fun steerAgent(
        agentId: String,
        turnId: String = "",
        method: SteerMethod = SteerMethod.SendNow,
        text: String? = null,
        promoteItemId: String? = null
    ): ReceiptRecord = throw UnsupportedOperationException("steerAgent is not implemented")
    suspend fun stopAgent(agentId: String, turnId: String = ""): ReceiptRecord =
        throw UnsupportedOperationException("stopAgent is not implemented")
    suspend fun pauseMission(missionId: String): ReceiptRecord =
        throw UnsupportedOperationException("pauseMission is not implemented")
    suspend fun resumeMission(missionId: String): ReceiptRecord =
        throw UnsupportedOperationException("resumeMission is not implemented")
    suspend fun revokeDevice(deviceId: String): ReceiptRecord =
        throw UnsupportedOperationException("revokeDevice is not implemented")
    suspend fun registerPushToken(token: String, privacy: PushPrivacy = PushPrivacy.Generic): ReceiptRecord =
        throw UnsupportedOperationException("registerPushToken is not implemented")
    suspend fun unregisterPushToken(): ReceiptRecord =
        throw UnsupportedOperationException("unregisterPushToken is not implemented")
    suspend fun suspendSync() {}
    suspend fun resumeSync() {}
    fun isSyncSuspended(): Boolean = false

    suspend fun listTranscriptPage(
        threadId: String,
        pageToken: String? = null,
        afterOrdinal: Long? = null,
        tail: Int? = null,
        maxTokens: Int? = null,
        maxItems: Int? = null
    ): TranscriptPageRecord = TranscriptPageRecord(emptyList(), PageInfo(null, false), truncated = false, nextAfterOrdinal = null)
    suspend fun listMissionsPage(projectId: String? = null, pageToken: String? = null): CursorPage<MissionRow> =
        CursorPage(emptyList(), PageInfo(null, false))
    suspend fun listRequestsPage(missionId: String? = null, pageToken: String? = null): CursorPage<NeedsYouItem> =
        CursorPage(emptyList(), PageInfo(null, false))
    suspend fun listDevicesPage(pageToken: String? = null): CursorPage<MobilePairedDevice> =
        CursorPage(emptyList(), PageInfo(null, false))
    suspend fun listMarkersPage(threadId: String, pageToken: String? = null): CursorPage<MobileMarker> =
        CursorPage(emptyList(), PageInfo(null, false))

    suspend fun docsForFiles(projectId: String, paths: List<String>): DocsForFilesRecord =
        DocsForFilesRecord(emptyList(), truncated = false)
    suspend fun markDocVerified(projectId: String, docId: String, commit: String): Boolean = false
    suspend fun upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: Long): ReceiptRecord =
        throw UnsupportedOperationException("upsertDoc is not implemented")
    suspend fun rebuildDocsIndex(projectId: String): Boolean = false
}

interface FfiHostsBridge {
    suspend fun connectHost(envId: String): Boolean
    suspend fun fetchPairedHosts(): List<PairedHostRecord> = emptyList()
    suspend fun beginPairingQr(qrText: String, address: String): PendingPairingRecord? = null
    suspend fun beginPairingTyped(address: String, code: String): PendingPairingRecord? = null
    suspend fun confirmPairing(pendingId: String): PairedHostRecord? = null
    suspend fun rejectPairing(pendingId: String): Boolean = false
    suspend fun forgetHost(envId: String): Boolean = false
    suspend fun enableCoordination(envId: String, coordinationUrl: String): HostModesRecord? = null
    suspend fun disableCoordination(envId: String): HostModesRecord? = null
    suspend fun enableDirectPublic(envId: String, endpoint: String, allowedCidrs: List<String>, riskAcknowledged: Boolean): HostModesRecord? = null
    suspend fun disableDirectPublic(envId: String): HostModesRecord? = null
    suspend fun setRouteOrder(envId: String, order: List<RouteMode>): HostModesRecord? = null
    suspend fun discardRetiredIntents(envId: String, clientRequestIds: List<String>): Int = 0
    suspend fun fetchRetiredIntents(envId: String): List<PendingOutboxItem> = emptyList()
}

interface FfiBridgeAdapter : FfiSessionBridge, FfiHostsBridge

class FfiAkortMobileClient(
    @Suppress("UNUSED_PARAMETER") initialMode: BackendMode,
    private val adapter: FfiBridgeAdapter
) : AkortMobileClient {
    override val mode: BackendMode get() = adapter.mode
    private val bridge: FfiSessionBridge get() = adapter
    private val hostBridge: FfiHostsBridge get() = adapter

    override fun close() = bridge.close()
    override suspend fun refreshSnapshot() = bridge.refreshSnapshot()
    override fun sessionEnvironmentId(): String = bridge.sessionEnvironmentId()
    override fun newRequestId(): String = bridge.newRequestId()
    override suspend fun sendMessage(environmentId: String, threadId: String, text: String): ReceiptRecord =
        bridge.sendMessage(environmentId, threadId, text)
    override suspend fun queueDraft(environmentId: String, threadId: String, text: String, clientRequestId: String) =
        bridge.queueDraft(environmentId, threadId, text, clientRequestId)
    override suspend fun deliverDraft(environmentId: String, clientRequestId: String): ReceiptRecord =
        bridge.deliverDraft(environmentId, clientRequestId)
    override suspend fun steerAgent(
        agentId: String,
        turnId: String,
        method: SteerMethod,
        text: String?,
        promoteItemId: String?
    ): ReceiptRecord = bridge.steerAgent(agentId, turnId, method, text, promoteItemId)
    override suspend fun stopAgent(agentId: String, turnId: String): ReceiptRecord = bridge.stopAgent(agentId, turnId)
    override suspend fun pauseMission(missionId: String): ReceiptRecord = bridge.pauseMission(missionId)
    override suspend fun resumeMission(missionId: String): ReceiptRecord = bridge.resumeMission(missionId)
    override suspend fun answerRequest(requestId: String, answer: String, optionKey: String?): ReceiptRecord =
        bridge.answerRequest(requestId, answer, optionKey)
    override suspend fun fetchPendingOutbox(): List<PendingOutboxItem> = bridge.fetchPendingOutbox()
    override suspend fun fetchDesignGates(): List<DesignGateRecord> = bridge.fetchDesignGates()
    override suspend fun fetchPlanAdoptions(): List<PlanAdoptionRecord> = bridge.fetchPlanAdoptions()
    override suspend fun fetchMissionRoiSummaries(): Map<String, MissionRoiSummaryRecord> = bridge.fetchMissionRoiSummaries()
    override suspend fun openMissionTree(missionId: String) = bridge.openMissionTree(missionId)
    override suspend fun closeMissionTree(missionId: String) = bridge.closeMissionTree(missionId)
    override suspend fun openThreadTranscript(threadId: String) = bridge.openThreadTranscript(threadId)
    override suspend fun closeThreadTranscript(threadId: String) = bridge.closeThreadTranscript(threadId)
    override suspend fun openThreadQueue(threadId: String) = bridge.openThreadQueue(threadId)
    override suspend fun closeThreadQueue(threadId: String) = bridge.closeThreadQueue(threadId)
    override suspend fun refreshHarnessCapabilities(harnessKey: String): List<CapabilitySupport> = bridge.refreshHarnessCapabilities(harnessKey)
    override suspend fun connectHost(envId: String): Boolean = hostBridge.connectHost(envId)
    override suspend fun fetchSnapshotRecord(): FfiSnapshotRecord? = bridge.snapshot()
    override fun hasActiveSession(): Boolean = bridge.hasActiveSession()
    override fun observeSnapshots(onUpdate: () -> Unit): Long? = bridge.subscribe { onUpdate() }
    override fun unsubscribeSnapshots(subscriptionId: Long) = bridge.unsubscribe(subscriptionId)

    override suspend fun fetchMissions(): List<MissionRow> = bridge.fetchMissions()
    override suspend fun fetchThreadMessages(threadId: String): List<ThreadMessage> = bridge.fetchThreadMessages(threadId)
    override suspend fun fetchTreeNodes(missionId: String): List<TreeNodeRow> = bridge.fetchTreeNodes(missionId)
    override suspend fun fetchNeedsYou(): List<NeedsYouItem> = bridge.fetchNeedsYou()
    override suspend fun fetchMachines(): List<SovereignMachine> = bridge.fetchMachines()
    override suspend fun fetchCapabilities(): List<HarnessCapabilityRow> = bridge.fetchCapabilities()
    override suspend fun fetchAccounts(): List<AccountRecord> = bridge.fetchAccounts()
    override suspend fun fetchFallbackPolicy(): FallbackPolicy = bridge.fetchFallbackPolicy()
    override suspend fun fetchRecoveryBatch(): RecoveryBatch? = bridge.fetchRecoveryBatch()
    override suspend fun listRecoveryLeads(recoveryId: String, pageToken: String?): RecoveryLeadPage = bridge.listRecoveryLeads(recoveryId, pageToken)
    override suspend fun resumeAll(recoveryId: String, leadIds: List<String>, idempotencyKey: String): ResumeAllResponse = bridge.resumeAll(recoveryId, leadIds, idempotencyKey)
    override suspend fun listRecoveryOutcomes(recoveryId: String, idempotencyKey: String, pageToken: String?): ResumeAllResponse = bridge.listRecoveryOutcomes(recoveryId, idempotencyKey, pageToken)
    override suspend fun setAccountStatus(request: SetAccountStatusRequest): AccountRecord? = bridge.setAccountStatus(request)
    override suspend fun setFallbackPolicy(policy: FallbackPolicy): FallbackPolicy = bridge.setFallbackPolicy(policy)

    override suspend fun refreshAccountSources(): List<AccountSourceRecord> = bridge.refreshAccountSources()
    override suspend fun addAccountSource(input: AccountSourceInput): AccountSourceRecord? = bridge.addAccountSource(input)
    override suspend fun updateAccountSource(input: AccountSourceInput): AccountSourceRecord? = bridge.updateAccountSource(input)
    override suspend fun setAccountSourceEnabled(sourceId: String, enabled: Boolean): AccountSourceRecord? = bridge.setAccountSourceEnabled(sourceId, enabled)
    override suspend fun removeAccountSource(sourceId: String): Boolean = bridge.removeAccountSource(sourceId)
    override suspend fun reorderAccountSources(harnessKey: String, sourceIds: List<String>): List<AccountSourceRecord> = bridge.reorderAccountSources(harnessKey, sourceIds)

    override suspend fun approveModel(requestId: String, binding: ModelApprovalBindingRecord): Boolean = bridge.approveModel(requestId, binding)
    override suspend fun denyModel(requestId: String): Boolean = bridge.denyModel(requestId)
    override suspend fun fetchModelApprovalPolicy(roleKey: String, modelKey: String): ModelApprovalPolicyRecord? = bridge.fetchModelApprovalPolicy(roleKey, modelKey)
    override suspend fun fetchModelApprovalPolicies(): List<ModelApprovalPolicyRecord> = bridge.fetchModelApprovalPolicies()
    override suspend fun saveModelApprovalPolicy(policy: ModelApprovalPolicyRecord): ModelApprovalPolicyRecord = bridge.saveModelApprovalPolicy(policy)
    override suspend fun answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision): Boolean = bridge.answerBrowserOriginApproval(requestId, decision)
    override suspend fun refreshTabBindings(): List<BrowserTabBindingRecord> = bridge.refreshTabBindings()

    override suspend fun fetchArtifact(artifactId: String, expectedSha256: String, maxBytes: Long?): Result<ArtifactBytesResult> {
        val limit = maxBytes ?: MAX_MOBILE_ARTIFACT_BYTES
        if (limit <= 0L || limit > MAX_MOBILE_ARTIFACT_BYTES) {
            return Result.failure(IllegalArgumentException("maxBytes out of range"))
        }
        return bridge.fetchArtifact(artifactId, expectedSha256, limit).mapCatching { result ->
            if (result.totalBytes > limit || result.bytes.size.toLong() > limit) {
                throw IllegalArgumentException("Artifact exceeds max bytes")
            }
            if (!result.sha256.equals(expectedSha256, ignoreCase = true)) {
                throw IllegalStateException("Artifact digest mismatch")
            }
            result
        }
    }

    override suspend fun latestHandoff(threadId: String): HandoffNoticeRecord? = bridge.latestHandoff(threadId)
    override suspend fun switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy): Boolean = bridge.switchAgentRoute(agentId, target, applyTiming, contextPolicy)
    override suspend fun restartAgent(agentId: String, contextPolicy: ContextPolicy): Boolean = bridge.restartAgent(agentId, contextPolicy)
    override suspend fun failbackAgent(agentId: String, pinGeneration: Long): Boolean = bridge.failbackAgent(agentId, pinGeneration)
    override suspend fun handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: Long): Boolean = bridge.handoffMission(missionId, destinationEnvironmentId, checkpoint, handoffFence)

    override suspend fun refreshDesignGate(nodeId: String): DesignGateRecord? = bridge.refreshDesignGate(nodeId)
    override suspend fun approveDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, contentDigest: String): Boolean = bridge.approveDesign(nodeId, reviewedStructuralRevision, artifactRevision, contentDigest)
    override suspend fun reviseDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, feedback: String): Boolean = bridge.reviseDesign(nodeId, reviewedStructuralRevision, artifactRevision, feedback)
    override suspend fun waiveDesignGate(nodeId: String, reviewedStructuralRevision: Long, reason: String): Boolean = bridge.waiveDesignGate(nodeId, reviewedStructuralRevision, reason)

    override suspend fun adoptAgent(nodeId: String, agentId: String): Boolean = bridge.adoptAgent(nodeId, agentId)
    override suspend fun inspectLane(nodeId: String): LaneInspectionRecord? = bridge.inspectLane(nodeId)
    override suspend fun refreshThreadReadGrants(): List<ThreadReadGrantRecord> = bridge.refreshThreadReadGrants()
    override suspend fun createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind): Boolean = bridge.createThreadReadGrant(threadId, granteeId, granteeKind)
    override suspend fun revokeThreadReadGrant(grantId: String): Boolean = bridge.revokeThreadReadGrant(grantId)

    override suspend fun refreshMissionRoi(missionId: String): MissionRoiSummaryRecord? = bridge.refreshMissionRoi(missionId)
    override suspend fun fetchDelegationEfficiency(): DelegationEfficiencyRecord? = bridge.fetchDelegationEfficiency()

    override suspend fun refreshDocs(projectId: String, kind: DocKind?): List<DocMetaRecord> = bridge.refreshDocs(projectId, kind)
    override suspend fun searchDocs(projectId: String, query: String, kind: DocKind?): List<DocSectionHitRecord> = bridge.searchDocs(projectId, query, kind)
    override suspend fun readDoc(projectId: String, docId: String, tocOnly: Boolean, section: String?): DocReadResultRecord? = bridge.readDoc(projectId, docId, tocOnly, section)
    override suspend fun refreshStaleDocs(projectId: String): List<DocMetaRecord> = bridge.refreshStaleDocs(projectId)

    override suspend fun refreshUpdateStatus(): UpdateStatusRecord? = bridge.refreshUpdateStatus()
    override suspend fun checkForUpdate(manifestUrl: String?): UpdateStatusRecord? = bridge.checkForUpdate(manifestUrl)
    override suspend fun stageUpdate(version: String): UpdateStatusRecord? = bridge.stageUpdate(version)
    override suspend fun applyUpdate(version: String, target: UpdateApplyTarget?, drainMode: UpdateDrainMode?, graceSecs: Int?): UpdateStatusRecord? = bridge.applyUpdate(version, target, drainMode, graceSecs)
    override suspend fun cancelUpdate(version: String?): UpdateStatusRecord? = bridge.cancelUpdate(version)
    override suspend fun saveUpdatePolicy(policy: UpdatePolicyRecord): UpdateStatusRecord? = bridge.saveUpdatePolicy(policy)

    override suspend fun cancelOutboxEntry(clientRequestId: String): Boolean = bridge.cancelOutboxEntry(clientRequestId)
    override suspend fun editOutboxEntry(clientRequestId: String, newBody: String): PendingOutboxItem? = bridge.editOutboxEntry(clientRequestId, newBody)
    override suspend fun flushOutbox(): List<PendingOutboxItem> = bridge.flushOutbox()

    override suspend fun fetchPairedHosts(): List<PairedHostRecord> = hostBridge.fetchPairedHosts()
    override suspend fun beginPairingQr(qrText: String, address: String): PendingPairingRecord? = hostBridge.beginPairingQr(qrText, address)
    override suspend fun beginPairingTyped(address: String, code: String): PendingPairingRecord? = hostBridge.beginPairingTyped(address, code)
    override suspend fun confirmPairing(pendingId: String): PairedHostRecord? = hostBridge.confirmPairing(pendingId)
    override suspend fun rejectPairing(pendingId: String): Boolean = hostBridge.rejectPairing(pendingId)
    override suspend fun forgetHost(envId: String): Boolean = hostBridge.forgetHost(envId)
    override suspend fun enableCoordination(envId: String, coordinationUrl: String): HostModesRecord? = hostBridge.enableCoordination(envId, coordinationUrl)
    override suspend fun disableCoordination(envId: String): HostModesRecord? = hostBridge.disableCoordination(envId)
    override suspend fun enableDirectPublic(envId: String, endpoint: String, allowedCidrs: List<String>, riskAcknowledged: Boolean): HostModesRecord? =
        hostBridge.enableDirectPublic(envId, endpoint, allowedCidrs, riskAcknowledged)
    override suspend fun disableDirectPublic(envId: String): HostModesRecord? = hostBridge.disableDirectPublic(envId)
    override suspend fun setRouteOrder(envId: String, order: List<RouteMode>): HostModesRecord? = hostBridge.setRouteOrder(envId, order)
    override suspend fun discardRetiredIntents(envId: String, clientRequestIds: List<String>): Int =
        hostBridge.discardRetiredIntents(envId, clientRequestIds)
    override suspend fun fetchRetiredIntents(envId: String): List<PendingOutboxItem> =
        hostBridge.fetchRetiredIntents(envId)

    override suspend fun revokeDevice(deviceId: String): ReceiptRecord = bridge.revokeDevice(deviceId)
    override suspend fun registerPushToken(token: String, privacy: PushPrivacy): ReceiptRecord = bridge.registerPushToken(token, privacy)
    override suspend fun unregisterPushToken(): ReceiptRecord = bridge.unregisterPushToken()
    override suspend fun suspendSync() = bridge.suspendSync()
    override suspend fun resumeSync() = bridge.resumeSync()
    override fun isSyncSuspended(): Boolean = bridge.isSyncSuspended()

    override suspend fun listTranscriptPage(
        threadId: String,
        pageToken: String?,
        afterOrdinal: Long?,
        tail: Int?,
        maxTokens: Int?,
        maxItems: Int?
    ): TranscriptPageRecord = bridge.listTranscriptPage(threadId, pageToken, afterOrdinal, tail, maxTokens, maxItems)
    override suspend fun listMissionsPage(projectId: String?, pageToken: String?): CursorPage<MissionRow> =
        bridge.listMissionsPage(projectId, pageToken)
    override suspend fun listRequestsPage(missionId: String?, pageToken: String?): CursorPage<NeedsYouItem> =
        bridge.listRequestsPage(missionId, pageToken)
    override suspend fun listDevicesPage(pageToken: String?): CursorPage<MobilePairedDevice> =
        bridge.listDevicesPage(pageToken)
    override suspend fun listMarkersPage(threadId: String, pageToken: String?): CursorPage<MobileMarker> =
        bridge.listMarkersPage(threadId, pageToken)

    override suspend fun docsForFiles(projectId: String, paths: List<String>): DocsForFilesRecord =
        bridge.docsForFiles(projectId, paths)
    override suspend fun markDocVerified(projectId: String, docId: String, commit: String): Boolean =
        bridge.markDocVerified(projectId, docId, commit)
    override suspend fun upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: Long): ReceiptRecord =
        bridge.upsertDoc(projectId, relPath, markdown, expectedRevision)
    override suspend fun rebuildDocsIndex(projectId: String): Boolean = bridge.rebuildDocsIndex(projectId)
}

class LazyUniFfiBridgeAdapter(
    private val storageDir: String,
    private val deviceId: String,
    private val principalId: String,
    private val deviceLabel: String,
    private val secretStore: SecureSecretStore,
    private val directGrpcEndpoint: String? = null,
    private val directEnvironmentId: String = "env-studio"
) : FfiBridgeAdapter {
    private val initMutex = Mutex()
    private val observerLock = Any()
    private val nextObserverId = AtomicLong(0L)
    private val pendingObservers = ConcurrentHashMap<Long, (FfiSnapshotRecord) -> Unit>()
    private val delegatedSubscriptions = ConcurrentHashMap<Long, Long>()

    @Volatile
    private var delegate: UniFfiBridgeAdapter? = null

    @Volatile
    private var closed: Boolean = false

    override val mode: BackendMode
        get() = delegate?.mode ?: BackendMode.Grpc(directGrpcEndpoint.orEmpty())

    override fun hasActiveSession(): Boolean = delegate?.hasActiveSession() == true

    override fun isSyncSuspended(): Boolean = delegate?.isSyncSuspended() ?: false

    private suspend fun ensureAdapter(): UniFfiBridgeAdapter {
        delegate?.let { return it }
        return initMutex.withLock {
            if (closed) throw IllegalStateException("UniFFI bridge adapter is closed")
            delegate?.let { return@withLock it }
            val opened = if (!directGrpcEndpoint.isNullOrBlank()) {
                UniFfiBridgeAdapter.connect(
                    mode = BackendMode.Grpc(directGrpcEndpoint),
                    environmentId = directEnvironmentId,
                    principalId = principalId,
                    deviceId = deviceId,
                    secretStore = secretStore,
                    storageDir = storageDir
                )
            } else {
                UniFfiBridgeAdapter.openHosts(
                    storageDir = storageDir,
                    deviceId = deviceId,
                    principalId = principalId,
                    deviceLabel = deviceLabel,
                    secretStore = secretStore,
                    initialEnvId = null
                )
            }
            val shouldClose = synchronized(observerLock) {
                if (closed) {
                    true
                } else {
                    delegate = opened
                    pendingObservers.forEach { (localId, observer) ->
                        delegatedSubscriptions[localId] = opened.subscribe(observer)
                    }
                    false
                }
            }
            if (shouldClose) {
                opened.close()
                throw IllegalStateException("UniFFI bridge adapter was closed during initialization")
            }
            opened
        }
    }

    override fun close() {
        val toClose = synchronized(observerLock) {
            closed = true
            pendingObservers.clear()
            delegatedSubscriptions.clear()
            val current = delegate
            delegate = null
            current
        }
        toClose?.close()
    }

    override fun subscribe(observer: (FfiSnapshotRecord) -> Unit): Long {
        val localId = nextObserverId.incrementAndGet()
        synchronized(observerLock) {
            if (closed) return localId
            pendingObservers[localId] = observer
            delegate?.let { active ->
                delegatedSubscriptions[localId] = active.subscribe(observer)
            }
        }
        return localId
    }

    override fun unsubscribe(subscriptionId: Long) {
        synchronized(observerLock) {
            pendingObservers.remove(subscriptionId)
            val remoteId = delegatedSubscriptions.remove(subscriptionId)
            if (remoteId != null) {
                delegate?.unsubscribe(remoteId)
            }
        }
    }

    override suspend fun snapshot(): FfiSnapshotRecord = ensureAdapter().snapshot()
    override suspend fun refreshSnapshot() = ensureAdapter().refreshSnapshot()
    override fun sessionEnvironmentId(): String = delegate?.sessionEnvironmentId().orEmpty()
    override fun newRequestId(): String = UniFfiBridgeAdapter.newRequestId()
    override suspend fun sendMessage(environmentId: String, threadId: String, text: String): ReceiptRecord =
        ensureAdapter().sendMessage(environmentId, threadId, text)
    override suspend fun queueDraft(environmentId: String, threadId: String, text: String, clientRequestId: String) =
        ensureAdapter().queueDraft(environmentId, threadId, text, clientRequestId)
    override suspend fun deliverDraft(environmentId: String, clientRequestId: String): ReceiptRecord =
        ensureAdapter().deliverDraft(environmentId, clientRequestId)
    override suspend fun steerAgent(agentId: String, turnId: String, method: SteerMethod, text: String?, promoteItemId: String?): ReceiptRecord =
        ensureAdapter().steerAgent(agentId, turnId, method, text, promoteItemId)
    override suspend fun stopAgent(agentId: String, turnId: String): ReceiptRecord = ensureAdapter().stopAgent(agentId, turnId)
    override suspend fun pauseMission(missionId: String): ReceiptRecord = ensureAdapter().pauseMission(missionId)
    override suspend fun resumeMission(missionId: String): ReceiptRecord = ensureAdapter().resumeMission(missionId)
    override suspend fun answerRequest(requestId: String, answer: String, optionKey: String?): ReceiptRecord =
        ensureAdapter().answerRequest(requestId, answer, optionKey)
    override suspend fun fetchPendingOutbox(): List<PendingOutboxItem> = ensureAdapter().fetchPendingOutbox()
    override suspend fun fetchDesignGates(): List<DesignGateRecord> = ensureAdapter().fetchDesignGates()
    override suspend fun fetchPlanAdoptions(): List<PlanAdoptionRecord> = ensureAdapter().fetchPlanAdoptions()
    override suspend fun fetchMissionRoiSummaries(): Map<String, MissionRoiSummaryRecord> = ensureAdapter().fetchMissionRoiSummaries()
    override suspend fun openMissionTree(missionId: String) = ensureAdapter().openMissionTree(missionId)
    override suspend fun closeMissionTree(missionId: String) = ensureAdapter().closeMissionTree(missionId)
    override suspend fun openThreadTranscript(threadId: String) = ensureAdapter().openThreadTranscript(threadId)
    override suspend fun closeThreadTranscript(threadId: String) = ensureAdapter().closeThreadTranscript(threadId)
    override suspend fun openThreadQueue(threadId: String) = ensureAdapter().openThreadQueue(threadId)
    override suspend fun closeThreadQueue(threadId: String) = ensureAdapter().closeThreadQueue(threadId)
    override suspend fun refreshHarnessCapabilities(harnessKey: String): List<CapabilitySupport> =
        ensureAdapter().refreshHarnessCapabilities(harnessKey)
    override suspend fun fetchMissions(): List<MissionRow> = ensureAdapter().fetchMissions()
    override suspend fun fetchThreadMessages(threadId: String): List<ThreadMessage> = ensureAdapter().fetchThreadMessages(threadId)
    override suspend fun fetchTreeNodes(missionId: String): List<TreeNodeRow> = ensureAdapter().fetchTreeNodes(missionId)
    override suspend fun fetchNeedsYou(): List<NeedsYouItem> = ensureAdapter().fetchNeedsYou()
    override suspend fun fetchMachines(): List<SovereignMachine> = ensureAdapter().fetchMachines()
    override suspend fun fetchCapabilities(): List<HarnessCapabilityRow> = ensureAdapter().fetchCapabilities()
    override suspend fun fetchAccounts(): List<AccountRecord> = ensureAdapter().fetchAccounts()
    override suspend fun fetchFallbackPolicy(): FallbackPolicy = ensureAdapter().fetchFallbackPolicy()
    override suspend fun fetchRecoveryBatch(): RecoveryBatch? = ensureAdapter().fetchRecoveryBatch()
    override suspend fun listRecoveryLeads(recoveryId: String, pageToken: String?): RecoveryLeadPage =
        ensureAdapter().listRecoveryLeads(recoveryId, pageToken)
    override suspend fun resumeAll(recoveryId: String, leadIds: List<String>, idempotencyKey: String): ResumeAllResponse =
        ensureAdapter().resumeAll(recoveryId, leadIds, idempotencyKey)
    override suspend fun listRecoveryOutcomes(recoveryId: String, idempotencyKey: String, pageToken: String?): ResumeAllResponse =
        ensureAdapter().listRecoveryOutcomes(recoveryId, idempotencyKey, pageToken)
    override suspend fun setAccountStatus(request: SetAccountStatusRequest): AccountRecord? = ensureAdapter().setAccountStatus(request)
    override suspend fun setFallbackPolicy(policy: FallbackPolicy): FallbackPolicy = ensureAdapter().setFallbackPolicy(policy)
    override suspend fun refreshAccountSources(): List<AccountSourceRecord> = ensureAdapter().refreshAccountSources()
    override suspend fun addAccountSource(input: AccountSourceInput): AccountSourceRecord? = ensureAdapter().addAccountSource(input)
    override suspend fun updateAccountSource(input: AccountSourceInput): AccountSourceRecord? = ensureAdapter().updateAccountSource(input)
    override suspend fun setAccountSourceEnabled(sourceId: String, enabled: Boolean): AccountSourceRecord? =
        ensureAdapter().setAccountSourceEnabled(sourceId, enabled)
    override suspend fun removeAccountSource(sourceId: String): Boolean = ensureAdapter().removeAccountSource(sourceId)
    override suspend fun reorderAccountSources(harnessKey: String, sourceIds: List<String>): List<AccountSourceRecord> =
        ensureAdapter().reorderAccountSources(harnessKey, sourceIds)
    override suspend fun approveModel(requestId: String, binding: ModelApprovalBindingRecord): Boolean =
        ensureAdapter().approveModel(requestId, binding)
    override suspend fun denyModel(requestId: String): Boolean = ensureAdapter().denyModel(requestId)
    override suspend fun fetchModelApprovalPolicy(roleKey: String, modelKey: String): ModelApprovalPolicyRecord? =
        ensureAdapter().fetchModelApprovalPolicy(roleKey, modelKey)
    override suspend fun fetchModelApprovalPolicies(): List<ModelApprovalPolicyRecord> = ensureAdapter().fetchModelApprovalPolicies()
    override suspend fun saveModelApprovalPolicy(policy: ModelApprovalPolicyRecord): ModelApprovalPolicyRecord =
        ensureAdapter().saveModelApprovalPolicy(policy)
    override suspend fun answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision): Boolean =
        ensureAdapter().answerBrowserOriginApproval(requestId, decision)
    override suspend fun refreshTabBindings(): List<BrowserTabBindingRecord> = ensureAdapter().refreshTabBindings()
    override suspend fun fetchArtifact(artifactId: String, expectedSha256: String, maxBytes: Long?): Result<ArtifactBytesResult> =
        ensureAdapter().fetchArtifact(artifactId, expectedSha256, maxBytes)
    override suspend fun latestHandoff(threadId: String): HandoffNoticeRecord? = ensureAdapter().latestHandoff(threadId)
    override suspend fun switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy): Boolean =
        ensureAdapter().switchAgentRoute(agentId, target, applyTiming, contextPolicy)
    override suspend fun restartAgent(agentId: String, contextPolicy: ContextPolicy): Boolean =
        ensureAdapter().restartAgent(agentId, contextPolicy)
    override suspend fun failbackAgent(agentId: String, pinGeneration: Long): Boolean = ensureAdapter().failbackAgent(agentId, pinGeneration)
    override suspend fun handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: Long): Boolean =
        ensureAdapter().handoffMission(missionId, destinationEnvironmentId, checkpoint, handoffFence)
    override suspend fun refreshDesignGate(nodeId: String): DesignGateRecord? = ensureAdapter().refreshDesignGate(nodeId)
    override suspend fun approveDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, contentDigest: String): Boolean =
        ensureAdapter().approveDesign(nodeId, reviewedStructuralRevision, artifactRevision, contentDigest)
    override suspend fun reviseDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, feedback: String): Boolean =
        ensureAdapter().reviseDesign(nodeId, reviewedStructuralRevision, artifactRevision, feedback)
    override suspend fun waiveDesignGate(nodeId: String, reviewedStructuralRevision: Long, reason: String): Boolean =
        ensureAdapter().waiveDesignGate(nodeId, reviewedStructuralRevision, reason)
    override suspend fun adoptAgent(nodeId: String, agentId: String): Boolean = ensureAdapter().adoptAgent(nodeId, agentId)
    override suspend fun inspectLane(nodeId: String): LaneInspectionRecord? = ensureAdapter().inspectLane(nodeId)
    override suspend fun refreshThreadReadGrants(): List<ThreadReadGrantRecord> = ensureAdapter().refreshThreadReadGrants()
    override suspend fun createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind): Boolean =
        ensureAdapter().createThreadReadGrant(threadId, granteeId, granteeKind)
    override suspend fun revokeThreadReadGrant(grantId: String): Boolean = ensureAdapter().revokeThreadReadGrant(grantId)
    override suspend fun refreshMissionRoi(missionId: String): MissionRoiSummaryRecord? = ensureAdapter().refreshMissionRoi(missionId)
    override suspend fun fetchDelegationEfficiency(): DelegationEfficiencyRecord? = ensureAdapter().fetchDelegationEfficiency()
    override suspend fun refreshDocs(projectId: String, kind: DocKind?): List<DocMetaRecord> = ensureAdapter().refreshDocs(projectId, kind)
    override suspend fun searchDocs(projectId: String, query: String, kind: DocKind?): List<DocSectionHitRecord> =
        ensureAdapter().searchDocs(projectId, query, kind)
    override suspend fun readDoc(projectId: String, docId: String, tocOnly: Boolean, section: String?): DocReadResultRecord? =
        ensureAdapter().readDoc(projectId, docId, tocOnly, section)
    override suspend fun refreshStaleDocs(projectId: String): List<DocMetaRecord> = ensureAdapter().refreshStaleDocs(projectId)
    override suspend fun docsForFiles(projectId: String, paths: List<String>): DocsForFilesRecord =
        ensureAdapter().docsForFiles(projectId, paths)
    override suspend fun markDocVerified(projectId: String, docId: String, commit: String): Boolean =
        ensureAdapter().markDocVerified(projectId, docId, commit)
    override suspend fun upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: Long): ReceiptRecord =
        ensureAdapter().upsertDoc(projectId, relPath, markdown, expectedRevision)
    override suspend fun rebuildDocsIndex(projectId: String): Boolean = ensureAdapter().rebuildDocsIndex(projectId)
    override suspend fun refreshUpdateStatus(): UpdateStatusRecord? = ensureAdapter().refreshUpdateStatus()
    override suspend fun checkForUpdate(manifestUrl: String?): UpdateStatusRecord? = ensureAdapter().checkForUpdate(manifestUrl)
    override suspend fun stageUpdate(version: String): UpdateStatusRecord? = ensureAdapter().stageUpdate(version)
    override suspend fun applyUpdate(version: String, target: UpdateApplyTarget?, drainMode: UpdateDrainMode?, graceSecs: Int?): UpdateStatusRecord? =
        ensureAdapter().applyUpdate(version, target, drainMode, graceSecs)
    override suspend fun cancelUpdate(version: String?): UpdateStatusRecord? = ensureAdapter().cancelUpdate(version)
    override suspend fun saveUpdatePolicy(policy: UpdatePolicyRecord): UpdateStatusRecord? = ensureAdapter().saveUpdatePolicy(policy)
    override suspend fun cancelOutboxEntry(clientRequestId: String): Boolean = ensureAdapter().cancelOutboxEntry(clientRequestId)
    override suspend fun editOutboxEntry(clientRequestId: String, newBody: String): PendingOutboxItem? =
        ensureAdapter().editOutboxEntry(clientRequestId, newBody)
    override suspend fun flushOutbox(): List<PendingOutboxItem> = ensureAdapter().flushOutbox()
    override suspend fun revokeDevice(deviceId: String): ReceiptRecord = ensureAdapter().revokeDevice(deviceId)
    override suspend fun registerPushToken(token: String, privacy: PushPrivacy): ReceiptRecord = ensureAdapter().registerPushToken(token, privacy)
    override suspend fun unregisterPushToken(): ReceiptRecord = ensureAdapter().unregisterPushToken()
    override suspend fun suspendSync() {
        delegate?.suspendSync()
    }
    override suspend fun resumeSync() {
        delegate?.resumeSync()
    }
    override suspend fun listTranscriptPage(
        threadId: String,
        pageToken: String?,
        afterOrdinal: Long?,
        tail: Int?,
        maxTokens: Int?,
        maxItems: Int?
    ): TranscriptPageRecord = ensureAdapter().listTranscriptPage(threadId, pageToken, afterOrdinal, tail, maxTokens, maxItems)
    override suspend fun listMissionsPage(projectId: String?, pageToken: String?): CursorPage<MissionRow> =
        ensureAdapter().listMissionsPage(projectId, pageToken)
    override suspend fun listRequestsPage(missionId: String?, pageToken: String?): CursorPage<NeedsYouItem> =
        ensureAdapter().listRequestsPage(missionId, pageToken)
    override suspend fun listDevicesPage(pageToken: String?): CursorPage<MobilePairedDevice> = ensureAdapter().listDevicesPage(pageToken)
    override suspend fun listMarkersPage(threadId: String, pageToken: String?): CursorPage<MobileMarker> =
        ensureAdapter().listMarkersPage(threadId, pageToken)
    override suspend fun connectHost(envId: String): Boolean = ensureAdapter().connectHost(envId)
    override suspend fun fetchPairedHosts(): List<PairedHostRecord> = ensureAdapter().fetchPairedHosts()
    override suspend fun beginPairingQr(qrText: String, address: String): PendingPairingRecord? =
        ensureAdapter().beginPairingQr(qrText, address)
    override suspend fun beginPairingTyped(address: String, code: String): PendingPairingRecord? =
        ensureAdapter().beginPairingTyped(address, code)
    override suspend fun confirmPairing(pendingId: String): PairedHostRecord? = ensureAdapter().confirmPairing(pendingId)
    override suspend fun rejectPairing(pendingId: String): Boolean = ensureAdapter().rejectPairing(pendingId)
    override suspend fun forgetHost(envId: String): Boolean = ensureAdapter().forgetHost(envId)
    override suspend fun enableCoordination(envId: String, coordinationUrl: String): HostModesRecord? =
        ensureAdapter().enableCoordination(envId, coordinationUrl)
    override suspend fun disableCoordination(envId: String): HostModesRecord? = ensureAdapter().disableCoordination(envId)
    override suspend fun enableDirectPublic(envId: String, endpoint: String, allowedCidrs: List<String>, riskAcknowledged: Boolean): HostModesRecord? =
        ensureAdapter().enableDirectPublic(envId, endpoint, allowedCidrs, riskAcknowledged)
    override suspend fun disableDirectPublic(envId: String): HostModesRecord? = ensureAdapter().disableDirectPublic(envId)
    override suspend fun setRouteOrder(envId: String, order: List<RouteMode>): HostModesRecord? = ensureAdapter().setRouteOrder(envId, order)
    override suspend fun discardRetiredIntents(envId: String, clientRequestIds: List<String>): Int =
        ensureAdapter().discardRetiredIntents(envId, clientRequestIds)
    override suspend fun fetchRetiredIntents(envId: String): List<PendingOutboxItem> = ensureAdapter().fetchRetiredIntents(envId)
}
