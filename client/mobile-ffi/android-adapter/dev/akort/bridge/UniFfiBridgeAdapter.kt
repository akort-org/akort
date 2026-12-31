package dev.akort.bridge

import dev.akort.ffi.*
import dev.akort.theme.AgentState
import dev.akort.theme.ReconnectingOverlay
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.atomic.AtomicLong

enum class PushPrivacy { Generic, Typed }

data class CursorPage<T>(val rows: List<T>, val pageInfo: PageInfo)

data class TranscriptPageRecord(
    val messages: List<ThreadMessage>,
    val pageInfo: PageInfo,
    val truncated: Boolean,
    val nextAfterOrdinal: Long?
)

data class DocsForFilesRecord(val rows: List<DocMetaRecord>, val truncated: Boolean)

class UniFfiBridgeAdapter private constructor(
    initialMode: BackendMode,
    private val hosts: MobileHosts
) : FfiBridgeAdapter {
    @Volatile
    private var currentMode: BackendMode = initialMode

    override val mode: BackendMode get() = currentMode

    private val lock = Any()
    private var session: MobileSession? = null
    private var subscriptionId: ULong? = null
    private var activeObserver: SessionObserver? = null

    @Volatile
    private var cached: MobileSnapshot? = null

    @Volatile
    private var lastConfirmedFallbackPolicy: FallbackPolicy? = null

    private val listeners = ConcurrentHashMap<Long, (FfiSnapshotRecord) -> Unit>()
    private val nextListenerId = AtomicLong(0L)

    private inner class SessionObserver : MobileObserver {
        override fun onSnapshot(snapshot: MobileSnapshot) {
            synchronized(lock) {
                if (activeObserver !== this) return
                cached = snapshot
            }
            if (listeners.isEmpty()) return
            val record = toRecord(snapshot)
            listeners.values.forEach { it(record) }
        }
    }

    fun createClient(): FfiAkortMobileClient = FfiAkortMobileClient(mode, this)

    private fun attach(next: MobileSession) {
        val observer = SessionObserver()
        val (previous, previousSubscription) = synchronized(lock) {
            val detached = session to subscriptionId
            session = next
            subscriptionId = null
            activeObserver = observer
            cached = null
            lastConfirmedFallbackPolicy = null
            detached
        }
        if (previous != null) {
            previousSubscription?.let { previous.unsubscribe(it) }
            previous.closeSession()
            previous.close()
        }
        try {
            val subscription = next.subscribe(observer)
            val snapshot = next.snapshot()
            synchronized(lock) {
                if (session === next) {
                    subscriptionId = subscription
                    cached = snapshot
                }
            }
        } catch (error: Throwable) {
            synchronized(lock) {
                if (session === next) {
                    session = null
                    activeObserver = null
                }
            }
            next.closeSession()
            next.close()
            throw error
        }
    }

    private fun activeSessionOrNull(): MobileSession? = synchronized(lock) { session }

    private fun requireSession(): MobileSession =
        activeSessionOrNull() ?: throw IllegalStateException("No paired host is connected")

    override fun hasActiveSession(): Boolean = activeSessionOrNull() != null

    private suspend fun <T> io(block: (MobileSession) -> T): T = withContext(Dispatchers.IO) { block(requireSession()) }

    private suspend fun <T> readIo(empty: T, block: (MobileSession) -> T): T = withContext(Dispatchers.IO) {
        val active = activeSessionOrNull() ?: return@withContext empty
        block(active)
    }

    private suspend fun <T> hostsIo(block: (MobileHosts) -> T): T = withContext(Dispatchers.IO) { block(hosts) }

    private suspend fun refreshCached(): MobileSnapshot = io { current ->
        val snapshot = current.snapshot()
        synchronized(lock) { if (session === current) cached = snapshot }
        snapshot
    }

    private suspend fun current(): MobileSnapshot = cached ?: if (hasActiveSession()) refreshCached() else EMPTY_SNAPSHOT

    private fun newerConfirmedPolicy(projected: FallbackPolicy?): FallbackPolicy? {
        val confirmed = lastConfirmedFallbackPolicy ?: return projected
        if (projected == null || projected.id != confirmed.id) return projected ?: confirmed
        return if (projected.revision < confirmed.revision) confirmed else projected
    }

    private suspend fun receipt(action: String, block: (MobileSession) -> MobileReceipt): ReceiptRecord {
        val mapped = mapReceipt(io(block))
        refreshCached()
        if (mapped.phase == ReceiptPhase.Rejected || mapped.phase == ReceiptPhase.Failed) {
            throw BridgeReceiptException(action, mapped)
        }
        return mapped
    }

    private suspend fun confirmed(action: String, block: (MobileSession) -> MobileReceipt): Boolean {
        receipt(action, block)
        return true
    }

    private inline fun <T> nullIfNotFound(block: () -> T): T? = try {
        block()
    } catch (missing: MobileException.NotFound) {
        null
    }

    override fun close() {
        val (current, subscription) = synchronized(lock) {
            val detached = session to subscriptionId
            session = null
            subscriptionId = null
            activeObserver = null
            cached = null
            detached
        }
        listeners.clear()
        if (current != null) {
            subscription?.let { current.unsubscribe(it) }
            current.closeSession()
            current.close()
        }
        hosts.close()
    }

    override fun subscribe(observer: (FfiSnapshotRecord) -> Unit): Long {
        val id = nextListenerId.incrementAndGet()
        listeners[id] = observer
        return id
    }

    override fun unsubscribe(subscriptionId: Long) {
        listeners.remove(subscriptionId)
    }

    override suspend fun snapshot(): FfiSnapshotRecord = toRecord(current())

    override suspend fun refreshSnapshot() {
        if (hasActiveSession()) refreshCached()
    }

    override suspend fun answerRequest(requestId: String, answer: String, optionKey: String?): ReceiptRecord {
        val wireAnswer = if (optionKey != null) MobileRequestAnswer.OptionKey(optionKey) else MobileRequestAnswer.CustomText(answer)
        val mapped = mapReceipt(io { it.answerRequest(requestId, wireAnswer) })
        refreshCached()
        return mapped
    }

    override suspend fun fetchPendingOutbox(): List<PendingOutboxItem> = current().outbox.map(::mapOutboxEntry)

    override suspend fun fetchDesignGates(): List<DesignGateRecord> = current().designGates.map(::mapDesignGate)

    override suspend fun fetchPlanAdoptions(): List<PlanAdoptionRecord> = current().planAdoptions.map(::mapPlanAdoption)

    override suspend fun fetchMissionRoiSummaries(): Map<String, MissionRoiSummaryRecord> =
        current().missionRoiSummaries.associate { it.missionId to mapMissionRoi(it) }

    override suspend fun openMissionTree(missionId: String) {
        val rootAgentId = current().missions.firstOrNull { it.id == missionId }?.rootId
            ?: throw NoSuchElementException("Unknown mission $missionId")
        io { it.openMissionTree(missionId, rootAgentId) }
    }

    override suspend fun closeMissionTree(missionId: String) = io { it.closeMissionTree(missionId) }

    override suspend fun openThreadTranscript(threadId: String) = io { it.openThreadTranscript(threadId) }

    override suspend fun closeThreadTranscript(threadId: String) = io { it.closeThreadTranscript(threadId) }

    override suspend fun openThreadQueue(threadId: String) = io { it.openThreadQueue(threadId) }

    override suspend fun closeThreadQueue(threadId: String) = io { it.closeThreadQueue(threadId) }

    override suspend fun refreshHarnessCapabilities(harnessKey: String): List<CapabilitySupport> {
        if (!hasActiveSession()) return emptyList()
        val fields = readIo(null) { it.refreshHarnessCapabilities(harnessKey) }?.map(::mapCapability) ?: return emptyList()
        if (hasActiveSession()) refreshCached()
        return padCapabilities(fields)
    }

    override suspend fun fetchMissions(): List<MissionRow> {
        val snapshot = current()
        return snapshot.missions.filterNot { it.archived }.map { mapMission(it, snapshot) }
    }

    override suspend fun fetchThreadMessages(threadId: String): List<ThreadMessage> =
        readIo(emptyList()) { it.threadTranscript(threadId, TRANSCRIPT_MAX_ITEMS) }.map(::mapTranscriptItem)

    override suspend fun fetchTreeNodes(missionId: String): List<TreeNodeRow> {
        val agents = current().agents.filter { it.missionId == missionId }
        val byId = agents.associateBy { it.id }
        val visibleChildren = agents.groupingBy { it.parentId }.eachCount()
        val blockingAncestors = mutableSetOf<String>()
        agents.filter { it.state == MobileAgentState.NEEDS_YOU }.forEach { agent ->
            var parentId = agent.parentId
            while (parentId != null && blockingAncestors.add(parentId)) {
                parentId = byId[parentId]?.parentId
            }
        }
        return agents.map { agent ->
            TreeNodeRow(
                id = agent.id,
                parentId = agent.parentId,
                missionId = missionId,
                title = agent.title,
                roleLabel = agent.roleKey,
                depth = agent.actualDepth.toSafeInt(),
                state = mapAgentState(agent.state),
                overlay = agent.overlay?.let(::mapOverlay),
                foldedCount = (agent.childCount.toSafeLong() - (visibleChildren[agent.id] ?: 0)).coerceAtLeast(0L).toInt(),
                hasBlockingDescendant = agent.id in blockingAncestors,
                threadId = agent.threadId,
                planNodeId = agent.planNodeId
            )
        }
    }

    override suspend fun fetchNeedsYou(): List<NeedsYouItem> = mapNeedsYouRequests(current())

    override suspend fun fetchMachines(): List<SovereignMachine> {
        val snapshot = current()
        val paired = hostsIo { it.hosts() }.associateBy { it.envId }
        return snapshot.environments.map { env ->
            SovereignMachine(
                id = env.id,
                name = env.name,
                transport = paired[env.id]?.let(::transportFor) ?: EnvironmentTransport.Local,
                latencyMs = env.latencyMs?.toSafeInt() ?: 0,
                lastContact = env.lastContactMs?.let(::formatAge) ?: "never",
                loadSummary = "${env.activeRoots} active roots",
                activeRoots = env.activeRoots.toSafeInt(),
                staleInterval = env.staleSinceMs?.let { "stale ${formatAge(it)}" } ?: "live",
                isConnected = env.staleSinceMs == null && !snapshot.isOffline,
                isCurrent = env.id == snapshot.environmentId
            )
        }
    }

    override suspend fun fetchCapabilities(): List<HarnessCapabilityRow> = current().harnesses.map { harness ->
        HarnessCapabilityRow(
            id = harness.harnessKey,
            name = harness.displayName,
            statusLabel = when (harness.status) {
                MobileHarnessConnection.CONNECTED -> "Connected"
                MobileHarnessConnection.AVAILABLE -> "Available"
                MobileHarnessConnection.DISABLED -> "Disabled"
            },
            fields = padCapabilities(harness.capabilities.map(::mapCapability))
        )
    }

    override suspend fun fetchAccounts(): List<AccountRecord> {
        val snapshot = current()
        val names = snapshot.harnesses.associate { it.harnessKey to it.displayName }
        return snapshot.accounts.map { mapAccount(it, names) }
    }

    override suspend fun fetchFallbackPolicy(): FallbackPolicy {
        val snapshot = current()
        val projected = snapshot.fallbackPolicies.firstOrNull()?.let { mapFallbackPolicy(it, snapshot) }
        return newerConfirmedPolicy(projected) ?: throw NoSuchElementException("No fallback policy is configured")
    }

    override suspend fun fetchRecoveryBatch(): RecoveryBatch? = current().recoveryBanner?.let { banner ->
        RecoveryBatch(
            recoveryId = banner.recoveryId,
            revision = banner.revision.toSafeLong(),
            createdAtMs = banner.createdAtMs,
            totalLeads = banner.totalLeads.toSafeInt(),
            unresolvedCount = banner.unresolvedCount.toSafeInt()
        )
    }

    override suspend fun listRecoveryLeads(recoveryId: String, pageToken: String?): RecoveryLeadPage {
        val page = readIo(null) { it.listRecoveryLeadsPage(recoveryId, PAGE_SIZE, pageToken.orEmpty()) }
            ?: return RecoveryLeadPage(emptyList(), PageInfo(null, false))
        val snapshot = current()
        val agents = snapshot.agents.associateBy { it.id }
        val missionTitles = snapshot.missions.associate { it.id to it.title }
        return RecoveryLeadPage(
            leads = page.leads.map { lead ->
                val agent = agents[lead.leadId]
                RecoveryLeadEntry(
                    leadId = lead.leadId,
                    title = agent?.title ?: lead.leadId,
                    missionName = agent?.missionId?.let { missionTitles[it] }.orEmpty(),
                    unresolved = lead.unresolved,
                    eligible = lead.unresolved,
                    lastOutcome = lead.lastOutcome?.let(::mapRecoveryOutcome)
                )
            },
            pageInfo = PageInfo(page.nextPageToken.ifEmpty { null }, page.hasMore)
        )
    }

    override suspend fun resumeAll(recoveryId: String, leadIds: List<String>, idempotencyKey: String): ResumeAllResponse {
        val result = io { it.resumeAllWithKey(recoveryId, leadIds, idempotencyKey) }
        refreshCached()
        return mapResumeAll(result)
    }

    override suspend fun listRecoveryOutcomes(recoveryId: String, idempotencyKey: String, pageToken: String?): ResumeAllResponse =
        readIo(null) { it.listRecoveryOutcomes(recoveryId, idempotencyKey, PAGE_SIZE, pageToken.orEmpty()) }?.let(::mapResumeAll)
            ?: ResumeAllResponse(recoveryId, emptyList(), PageInfo(null, false), 0)

    override suspend fun setAccountStatus(request: SetAccountStatusRequest): AccountRecord? {
        receipt("setAccountStatus") {
            it.setAccountStatus(request.harnessId, request.accountId, mobileLifecycleStatus(request.status), mobileDrainPolicy(request.drainPolicy))
        }
        return fetchAccounts().firstOrNull { it.id == request.accountId }
    }

    override suspend fun setFallbackPolicy(policy: FallbackPolicy): FallbackPolicy {
        val saved = receipt("setFallbackPolicy") { it.setFallbackPolicy(mobileFallbackPolicy(policy)) }
        if (saved.phase != ReceiptPhase.Accepted && saved.phase != ReceiptPhase.Completed) {
            throw BridgeReceiptException("setFallbackPolicy", saved)
        }
        val expectedRevision = maxOf(policy.revision + 1L, saved.revision)
        val snapshot = current()
        val confirmed = snapshot.fallbackPolicies
            .firstOrNull { it.id == policy.id && it.revision.toSafeLong() >= expectedRevision }
            ?.let { mapFallbackPolicy(it, snapshot) }
            ?: policy.copy(revision = expectedRevision)
        lastConfirmedFallbackPolicy = confirmed
        return confirmed
    }

    override suspend fun refreshAccountSources(): List<AccountSourceRecord> {
        if (!hasActiveSession()) return emptyList()
        val rows = mutableListOf<MobileAccountSourceRow>()
        var pageToken: String? = null
        do {
            val token = pageToken
            val page = readIo(null) { it.refreshAccountSources(token) } ?: break
            rows += page.rows
            pageToken = page.nextPageToken?.takeIf { !page.complete && it.isNotEmpty() && it != token }
        } while (pageToken != null)
        if (hasActiveSession()) refreshCached()
        return rows.map(::mapAccountSource)
    }

    override suspend fun addAccountSource(input: AccountSourceInput): AccountSourceRecord? {
        val mapped = receipt("addAccountSource") { it.addAccountSource(mobileAccountSourceInput(input)) }
        val id = input.id ?: mapped.resultId ?: return null
        return refreshAccountSources().firstOrNull { it.id == id }
    }

    override suspend fun updateAccountSource(input: AccountSourceInput): AccountSourceRecord? {
        val id = input.id ?: throw IllegalArgumentException("updateAccountSource requires an id")
        receipt("updateAccountSource") { it.updateAccountSource(mobileAccountSourceInput(input)) }
        return refreshAccountSources().firstOrNull { it.id == id }
    }

    override suspend fun setAccountSourceEnabled(sourceId: String, enabled: Boolean): AccountSourceRecord? {
        receipt("setAccountSourceEnabled") { it.setAccountSourceEnabled(sourceId, enabled) }
        return refreshAccountSources().firstOrNull { it.id == sourceId }
    }

    override suspend fun removeAccountSource(sourceId: String): Boolean {
        val mapped = receipt("removeAccountSource") { it.removeAccountSource(sourceId) }
        return mapped.phase == ReceiptPhase.Accepted || mapped.phase == ReceiptPhase.Completed
    }

    override suspend fun reorderAccountSources(harnessKey: String, sourceIds: List<String>): List<AccountSourceRecord> {
        receipt("reorderAccountSources") { it.reorderAccountSources(harnessKey, sourceIds) }
        return refreshAccountSources().filter { it.harnessKey == harnessKey }.sortedBy { it.priority }
    }

    override suspend fun approveModel(requestId: String, binding: ModelApprovalBindingRecord): Boolean =
        confirmed("approveModel") { it.approveModel(requestId, mobileModelApprovalBinding(binding)) }

    override suspend fun denyModel(requestId: String): Boolean = confirmed("denyModel") { it.denyModel(requestId) }

    override suspend fun fetchModelApprovalPolicy(roleKey: String, modelKey: String): ModelApprovalPolicyRecord? =
        readIo(null) { session -> nullIfNotFound { session.getModelApprovalPolicy(roleKey, modelKey) } }?.let(::mapModelApprovalPolicy)

    override suspend fun fetchModelApprovalPolicies(): List<ModelApprovalPolicyRecord> =
        current().modelApprovalPolicies.map(::mapModelApprovalPolicy)

    override suspend fun saveModelApprovalPolicy(policy: ModelApprovalPolicyRecord): ModelApprovalPolicyRecord {
        receipt("setModelApprovalPolicy") { it.setModelApprovalPolicy(mobileModelApprovalPolicy(policy)) }
        return current().modelApprovalPolicies
            .firstOrNull { it.roleKey == policy.roleKey && it.modelKey == policy.modelKey && it.policyRevision.toSafeLong() > policy.policyRevision }
            ?.let(::mapModelApprovalPolicy)
            ?: policy
    }

    override suspend fun answerBrowserOriginApproval(requestId: String, decision: ApprovalDecision): Boolean =
        confirmed("answerBrowserOriginApproval") { it.answerBrowserOriginApproval(requestId, mobileApprovalDecision(decision)) }

    override suspend fun refreshTabBindings(): List<BrowserTabBindingRecord> {
        val rows = mutableListOf<MobileBrowserTabBinding>()
        var pageToken: String? = null
        do {
            val token = pageToken
            val page = readIo(null) { it.refreshTabBindings(token) } ?: break
            rows += page.rows
            pageToken = page.nextPageToken?.takeIf { !page.complete && it.isNotEmpty() && it != token }
        } while (pageToken != null)
        return rows.map(::mapBrowserTabBinding)
    }

    override suspend fun fetchArtifact(artifactId: String, expectedSha256: String, maxBytes: Long?): Result<ArtifactBytesResult> {
        val limit = maxBytes ?: MAX_MOBILE_ARTIFACT_BYTES
        if (limit <= 0L || limit > MAX_MOBILE_ARTIFACT_BYTES) {
            return Result.failure(IllegalArgumentException("maxBytes must be in 1..$MAX_MOBILE_ARTIFACT_BYTES"))
        }
        val artifact = try {
            io { it.fetchArtifact(artifactId, expectedSha256, limit.toULong()) }
        } catch (cancelled: kotlinx.coroutines.CancellationException) {
            throw cancelled
        } catch (error: Throwable) {
            return Result.failure(error)
        }
        if (artifact.totalBytes > limit.toULong() || artifact.bytes.size.toLong() > limit) {
            return Result.failure(IllegalArgumentException("Artifact $artifactId exceeds max bytes"))
        }
        if (artifact.totalBytes != artifact.bytes.size.toULong()) {
            return Result.failure(IllegalStateException("Artifact $artifactId is incomplete"))
        }
        if (!artifact.sha256.equals(expectedSha256, ignoreCase = true)) {
            return Result.failure(IllegalStateException("Artifact digest mismatch for $artifactId"))
        }
        return Result.success(ArtifactBytesResult(artifact.artifactId, artifact.sha256, artifact.totalBytes.toSafeLong(), artifact.bytes))
    }

    override suspend fun latestHandoff(threadId: String): HandoffNoticeRecord? =
        readIo(null) { it.latestHandoff(threadId) }?.let(::mapHandoffNotice)

    override suspend fun switchAgentRoute(agentId: String, target: RouteTargetRecord, applyTiming: ApplyTiming, contextPolicy: ContextPolicy): Boolean =
        confirmed("setAgentRoute") {
            it.setAgentRoute(agentId, mobileRouteTarget(target), mobileApplyTiming(applyTiming), mobileContextPolicy(contextPolicy))
        }

    override suspend fun restartAgent(agentId: String, contextPolicy: ContextPolicy): Boolean =
        confirmed("restartAgent") { it.restartAgent(agentId, mobileContextPolicy(contextPolicy)) }

    override suspend fun failbackAgent(agentId: String, pinGeneration: Long): Boolean =
        confirmed("failbackAgent") { it.failbackAgent(agentId, pinGeneration.toWireULong()) }

    override suspend fun handoffMission(missionId: String, destinationEnvironmentId: String, checkpoint: EntityRefRecord?, handoffFence: Long): Boolean =
        confirmed("handoffMission") {
            it.handoffMission(
                missionId,
                destinationEnvironmentId,
                checkpoint?.let { ref -> MobileRef(ref.kind, ref.id, ref.revision.toWireULong()) },
                handoffFence.toWireULong()
            )
        }

    override suspend fun refreshDesignGate(nodeId: String): DesignGateRecord? =
        readIo(null) { session -> nullIfNotFound { session.refreshDesignGate(nodeId) } }?.let(::mapDesignGate)

    override suspend fun approveDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, contentDigest: String): Boolean =
        confirmed("approveDesign") {
            it.approveDesign(nodeId, reviewedStructuralRevision.toWireULong(), artifactRevision.toWireULong(), contentDigest)
        }

    override suspend fun reviseDesign(nodeId: String, reviewedStructuralRevision: Long, artifactRevision: Long, feedback: String): Boolean =
        confirmed("reviseDesign") {
            it.reviseDesign(nodeId, reviewedStructuralRevision.toWireULong(), artifactRevision.toWireULong(), feedback)
        }

    override suspend fun waiveDesignGate(nodeId: String, reviewedStructuralRevision: Long, reason: String): Boolean =
        confirmed("waiveDesignGate") { it.waiveDesignGate(nodeId, reviewedStructuralRevision.toWireULong(), reason) }

    override suspend fun adoptAgent(nodeId: String, agentId: String): Boolean =
        confirmed("adoptAgent") { it.adoptAgent(nodeId, agentId) }

    override suspend fun inspectLane(nodeId: String): LaneInspectionRecord? =
        readIo(null) { session -> nullIfNotFound { session.inspectLane(nodeId) } }?.let { lane ->
            LaneInspectionRecord(
                nodeId = lane.nodeId,
                missionId = lane.missionId,
                untriagedCount = lane.untriagedCount.toSafeLong(),
                blockingOpenCount = lane.blockingOpenCount.toSafeLong(),
                reviewRounds = lane.reviewRounds.toSafeInt(),
                verdict = lane.verdict,
                reviewedSha = lane.reviewedSha,
                adoption = lane.adoption?.let(::mapPlanAdoption),
                nodeStructuralRevision = lane.nodeStructuralRevision?.toSafeLong()
            )
        }

    override suspend fun refreshThreadReadGrants(): List<ThreadReadGrantRecord> {
        val rows = mutableListOf<MobileThreadReadGrant>()
        var pageToken: String? = null
        do {
            val token = pageToken
            val page = readIo(null) { it.refreshThreadReadGrants(token) } ?: break
            rows += page.rows
            pageToken = page.nextPageToken?.takeIf { !page.complete && it.isNotEmpty() && it != token }
        } while (pageToken != null)
        return rows.map(::mapThreadReadGrant)
    }

    override suspend fun createThreadReadGrant(threadId: String, granteeId: String, granteeKind: ThreadReadGranteeKind): Boolean =
        confirmed("createThreadReadGrant") {
            it.createThreadReadGrant(
                threadId,
                granteeId,
                when (granteeKind) {
                    ThreadReadGranteeKind.Principal -> MobileThreadReadGranteeKind.PRINCIPAL
                    ThreadReadGranteeKind.Agent -> MobileThreadReadGranteeKind.AGENT
                }
            )
        }

    override suspend fun revokeThreadReadGrant(grantId: String): Boolean =
        confirmed("revokeThreadReadGrant") { it.revokeThreadReadGrant(grantId) }

    override suspend fun refreshMissionRoi(missionId: String): MissionRoiSummaryRecord? =
        readIo(null) { session -> nullIfNotFound { session.refreshMissionRoi(missionId) } }?.let(::mapMissionRoi)

    override suspend fun fetchDelegationEfficiency(): DelegationEfficiencyRecord? =
        if (hasActiveSession()) mapDelegationEfficiency(current().delegationEfficiency) else null

    override suspend fun refreshDocs(projectId: String, kind: DocKind?): List<DocMetaRecord> {
        val wireKind = kind?.let(::mobileDocKind)
        return collectDocPages { token -> readIo(null) { it.listDocs(projectId, wireKind, PAGE_SIZE, token) } }
    }

    override suspend fun searchDocs(projectId: String, query: String, kind: DocKind?): List<DocSectionHitRecord> {
        val trimmed = query.trim()
        if (trimmed.isEmpty()) return emptyList()
        val page = readIo(null) { it.searchDocs(projectId, trimmed, kind?.let(::mobileDocKind), PAGE_SIZE, "") } ?: return emptyList()
        return page.rows.map { hit ->
            DocSectionHitRecord(
                docId = hit.docId,
                relPath = hit.relPath,
                heading = hit.heading,
                snippet = hit.snippet,
                score = hit.score,
                sectionSlug = hit.sectionSlug,
                tokenEstimate = hit.tokenEstimate.toSafeLong()
            )
        }
    }

    override suspend fun readDoc(projectId: String, docId: String, tocOnly: Boolean, section: String?): DocReadResultRecord? =
        readIo(null) { session -> nullIfNotFound { session.readDoc(projectId, docId, tocOnly, section) } }?.let { result ->
            DocReadResultRecord(
                meta = mapDocMeta(result.meta),
                content = when (val content = result.content) {
                    is MobileDocContent.Body -> DocContent.Body(content.markdown)
                    is MobileDocContent.Toc -> DocContent.Toc(
                        content.entries.map { DocTocEntryRecord(it.heading, it.level.toSafeInt(), it.tokenEstimate.toSafeLong()) }
                    )
                }
            )
        }

    override suspend fun refreshStaleDocs(projectId: String): List<DocMetaRecord> =
        collectDocPages { token -> readIo(null) { it.listStaleDocs(projectId, PAGE_SIZE, token) } }

    private suspend fun collectDocPages(fetch: suspend (String) -> MobileDocsIndexPage?): List<DocMetaRecord> {
        val rows = mutableListOf<MobileDocMeta>()
        var token = ""
        val seen = mutableSetOf<String>()
        while (true) {
            val page = fetch(token) ?: break
            rows += page.rows
            if (!page.hasMore || page.nextPageToken.isEmpty() || !seen.add(page.nextPageToken)) break
            token = page.nextPageToken
        }
        return rows.map(::mapDocMeta)
    }

    override suspend fun refreshUpdateStatus(): UpdateStatusRecord? = readIo(null) { it.refreshUpdateStatus() }?.let(::mapUpdateStatus)

    override suspend fun checkForUpdate(manifestUrl: String?): UpdateStatusRecord? {
        receipt("checkForUpdate") { it.checkForUpdate(manifestUrl) }
        return refreshUpdateStatus()
    }

    override suspend fun stageUpdate(version: String): UpdateStatusRecord? {
        receipt("stageUpdate") { it.stageUpdate(version) }
        return refreshUpdateStatus()
    }

    override suspend fun applyUpdate(version: String, target: UpdateApplyTarget?, drainMode: UpdateDrainMode?, graceSecs: Int?): UpdateStatusRecord? {
        receipt("applyUpdate") {
            it.applyUpdate(
                version,
                target?.let { value ->
                    when (value) {
                        UpdateApplyTarget.DesktopOnly -> MobileUpdateApplyTarget.DESKTOP_ONLY
                        UpdateApplyTarget.Daemon -> MobileUpdateApplyTarget.DAEMON
                    }
                },
                drainMode?.let { value ->
                    when (value) {
                        UpdateDrainMode.WaitActiveTurns -> MobileUpdateDrainMode.WAIT_ACTIVE_TURNS
                        UpdateDrainMode.HibernateNow -> MobileUpdateDrainMode.HIBERNATE_NOW
                    }
                },
                graceSecs?.toWireUInt()
            )
        }
        return refreshUpdateStatus()
    }

    override suspend fun cancelUpdate(version: String?): UpdateStatusRecord? {
        receipt("cancelUpdate") { it.cancelUpdate(version) }
        return refreshUpdateStatus()
    }

    override suspend fun saveUpdatePolicy(policy: UpdatePolicyRecord): UpdateStatusRecord? {
        receipt("setUpdatePolicy") {
            it.setUpdatePolicy(
                MobileUpdatePolicy(
                    autoCheck = policy.autoCheck,
                    autoStage = policy.autoStage,
                    channel = when (policy.channel) {
                        UpdateChannel.Stable -> MobileUpdateChannel.STABLE
                        UpdateChannel.Beta -> MobileUpdateChannel.BETA
                    },
                    drainGraceSecs = policy.drainGraceSecs.toWireUInt(),
                    manifestUrl = policy.manifestUrl
                )
            )
        }
        return refreshUpdateStatus()
    }

    override suspend fun cancelOutboxEntry(clientRequestId: String): Boolean {
        val cancelled = io { it.cancelOutboxEntry(clientRequestId) }
        refreshCached()
        return cancelled
    }

    override suspend fun editOutboxEntry(clientRequestId: String, newBody: String): PendingOutboxItem? {
        val edited = io { session -> nullIfNotFound { session.editOutboxEntry(clientRequestId, newBody) } }
        refreshCached()
        return edited?.let(::mapOutboxEntry)
    }

    override suspend fun flushOutbox(): List<PendingOutboxItem> {
        val before = current().outbox
        val receipts = io { it.flushOutbox() }
        refreshCached()
        val delivered = receipts
            .filter { it.phase == MobileReceiptPhase.ACCEPTED || it.phase == MobileReceiptPhase.COMPLETED }
            .map { it.clientRequestId }
            .toSet()
        return before.filter { it.clientRequestId in delivered }.map(::mapOutboxEntry)
    }

    override suspend fun connectHost(envId: String): Boolean {
        withContext(Dispatchers.IO) {
            val address = hosts.host(envId)?.address
            val next = hosts.connectHost(envId)
            attach(next)
            currentMode = BackendMode.Grpc(address ?: envId)
        }
        return true
    }

    override suspend fun fetchPairedHosts(): List<PairedHostRecord> = hostsIo { it.hosts() }.map(::mapHost)

    override suspend fun beginPairingQr(qrText: String, address: String): PendingPairingRecord? =
        mapPendingPairing(hostsIo { it.beginPairingQr(qrText, address) })

    override suspend fun beginPairingTyped(address: String, code: String): PendingPairingRecord? =
        mapPendingPairing(hostsIo { it.beginPairingTyped(address, code) })

    override suspend fun confirmPairing(pendingId: String): PairedHostRecord? = mapHost(hostsIo { it.confirmPairing(pendingId) })

    override suspend fun rejectPairing(pendingId: String): Boolean {
        hostsIo { it.rejectPairing(pendingId) }
        return true
    }

    override suspend fun forgetHost(envId: String): Boolean {
        hostsIo { it.forgetHost(envId) }
        return true
    }

    override suspend fun enableCoordination(envId: String, coordinationUrl: String): HostModesRecord? =
        mapHostModes(hostsIo { it.enableCoordination(envId, coordinationUrl) })

    override suspend fun disableCoordination(envId: String): HostModesRecord? = mapHostModes(hostsIo { it.disableCoordination(envId) })

    override suspend fun enableDirectPublic(envId: String, endpoint: String, allowedCidrs: List<String>, riskAcknowledged: Boolean): HostModesRecord? =
        mapHostModes(hostsIo { it.enableDirectPublic(envId, endpoint, allowedCidrs, riskAcknowledged) })

    override suspend fun disableDirectPublic(envId: String): HostModesRecord? = mapHostModes(hostsIo { it.disableDirectPublic(envId) })

    override suspend fun setRouteOrder(envId: String, order: List<RouteMode>): HostModesRecord? =
        mapHostModes(hostsIo { it.setRouteOrder(envId, order.map(::mobileRouteMode)) })

    override suspend fun discardRetiredIntents(envId: String, clientRequestIds: List<String>): Int =
        hostsIo { it.discardRetiredIntents(envId, clientRequestIds) }.toSafeInt()

    override suspend fun fetchRetiredIntents(envId: String): List<PendingOutboxItem> = hostsIo { it.retiredIntents(envId) }.map(::mapOutboxEntry)

    override fun sessionEnvironmentId(): String = cached?.environmentId.orEmpty()

    override fun newRequestId(): String = dev.akort.ffi.newRequestId()

    // No refresh in these: an exception after the call would claim that the message is not sent or stored.
    override suspend fun sendMessage(environmentId: String, threadId: String, text: String): ReceiptRecord =
        mapReceipt(io { it.sendMessage(environmentId, threadId, text) })

    override suspend fun queueDraft(environmentId: String, threadId: String, text: String, clientRequestId: String) =
        io { it.queueDraft(environmentId, threadId, text, clientRequestId) }

    override suspend fun deliverDraft(environmentId: String, clientRequestId: String): ReceiptRecord =
        mapReceipt(io { it.deliverDraft(environmentId, clientRequestId) })

    override suspend fun steerAgent(
        agentId: String,
        turnId: String,
        method: SteerMethod,
        text: String?,
        promoteItemId: String?
    ): ReceiptRecord = receipt("steerAgent") {
        it.steerAgent(agentId, turnId, mobileSteerMethod(method), text, promoteItemId)
    }

    override suspend fun stopAgent(agentId: String, turnId: String): ReceiptRecord =
        receipt("stopAgent") { it.stopAgent(agentId, turnId) }

    override suspend fun pauseMission(missionId: String): ReceiptRecord =
        receipt("pauseMission") { it.pauseTree(missionId) }

    override suspend fun resumeMission(missionId: String): ReceiptRecord =
        receipt("resumeMission") { it.resumeTree(missionId) }

    override suspend fun revokeDevice(deviceId: String): ReceiptRecord = receipt("revokeDevice") { it.revokeDevice(deviceId) }

    override suspend fun registerPushToken(token: String, privacy: PushPrivacy): ReceiptRecord =
        receipt("registerPushToken") {
            it.registerPushToken(
                MobilePushPlatform.ANDROID,
                token,
                when (privacy) {
                    PushPrivacy.Generic -> MobilePushPrivacy.GENERIC
                    PushPrivacy.Typed -> MobilePushPrivacy.TYPED
                }
            )
        }

    override suspend fun unregisterPushToken(): ReceiptRecord = receipt("unregisterPushToken") { it.unregisterPushToken(MobilePushPlatform.ANDROID) }

    override suspend fun suspendSync() {
        withContext(Dispatchers.IO) { activeSessionOrNull()?.suspend() }
    }

    override suspend fun resumeSync() {
        withContext(Dispatchers.IO) { activeSessionOrNull()?.resume() }
        if (hasActiveSession()) refreshCached()
    }

    override fun isSyncSuspended(): Boolean = activeSessionOrNull()?.isSuspended() ?: false

    override suspend fun listTranscriptPage(
        threadId: String,
        pageToken: String?,
        afterOrdinal: Long?,
        tail: Int?,
        maxTokens: Int?,
        maxItems: Int?
    ): TranscriptPageRecord {
        afterOrdinal?.let { require(it >= 0L) { "afterOrdinal must be non-negative" } }
        tail?.let { require(it >= 0) { "tail must be non-negative" } }
        maxTokens?.let { require(it >= 0) { "maxTokens must be non-negative" } }
        maxItems?.let { require(it >= 0) { "maxItems must be non-negative" } }
        val page = io {
            it.listTranscriptPage(
                threadId,
                PAGE_SIZE,
                pageToken.orEmpty(),
                afterOrdinal?.toULong(),
                tail?.toUInt(),
                maxTokens?.toUInt(),
                maxItems?.toUInt()
            )
        }
        return TranscriptPageRecord(
            messages = page.items.map(::mapTranscriptItem),
            pageInfo = PageInfo(page.nextPageToken.ifEmpty { null }, page.hasMore),
            truncated = page.truncated,
            nextAfterOrdinal = page.nextAfterOrdinal?.toSafeLong()
        )
    }

    override suspend fun listMissionsPage(projectId: String?, pageToken: String?): CursorPage<MissionRow> {
        val page = io { it.listMissionsPage(projectId, PAGE_SIZE, pageToken.orEmpty()) }
        val snapshot = current()
        return CursorPage(
            page.rows.filterNot { it.archived }.map { mapMission(it, snapshot) },
            PageInfo(page.nextPageToken.ifEmpty { null }, page.hasMore)
        )
    }

    override suspend fun listRequestsPage(missionId: String?, pageToken: String?): CursorPage<NeedsYouItem> {
        val page = io { it.listRequestsPage(missionId, PAGE_SIZE, pageToken.orEmpty()) }
        return CursorPage(mapNeedsYouRows(page.rows, current()), PageInfo(page.nextPageToken.ifEmpty { null }, page.hasMore))
    }

    override suspend fun listDevicesPage(pageToken: String?): CursorPage<MobilePairedDevice> {
        val page = io { it.listDevicesPage(PAGE_SIZE, pageToken.orEmpty()) }
        return CursorPage(page.rows, PageInfo(page.nextPageToken.ifEmpty { null }, page.hasMore))
    }

    override suspend fun listMarkersPage(threadId: String, pageToken: String?): CursorPage<MobileMarker> {
        val page = io { it.listMarkersPage(threadId, pageToken?.ifEmpty { null }) }
        val nextToken = page.nextPageToken?.ifEmpty { null }
        return CursorPage(page.rows, PageInfo(nextToken, !page.complete && nextToken != null))
    }

    override suspend fun docsForFiles(projectId: String, paths: List<String>): DocsForFilesRecord {
        val result = io { it.docsForFiles(projectId, paths) }
        return DocsForFilesRecord(result.rows.map(::mapDocMeta), result.truncated)
    }

    override suspend fun markDocVerified(projectId: String, docId: String, commit: String): Boolean =
        confirmed("markDocVerified") { it.markDocVerified(projectId, docId, commit) }

    override suspend fun upsertDoc(projectId: String, relPath: String, markdown: String, expectedRevision: Long): ReceiptRecord {
        require(expectedRevision >= 0L) { "expectedRevision must be non-negative" }
        return receipt("upsertDoc") { it.upsertDoc(projectId, relPath, markdown, expectedRevision.toULong()) }
    }

    override suspend fun rebuildDocsIndex(projectId: String): Boolean = confirmed("rebuildDocsIndex") { it.rebuildDocsIndex(projectId) }

    private fun toRecord(snapshot: MobileSnapshot): FfiSnapshotRecord {
        val names = snapshot.harnesses.associate { it.harnessKey to it.displayName }
        return FfiSnapshotRecord(
            revision = snapshot.revision.toSafeLong(),
            environmentId = snapshot.environmentId,
            isOffline = snapshot.isOffline,
            missions = snapshot.missions.filterNot { it.archived }.map { mapMission(it, snapshot) },
            needsYou = mapNeedsYouRequests(snapshot),
            recoveryBanner = snapshot.recoveryBanner?.let {
                RecoveryBatch(it.recoveryId, it.revision.toSafeLong(), it.createdAtMs, it.totalLeads.toSafeInt(), it.unresolvedCount.toSafeInt())
            },
            accounts = snapshot.accounts.map { mapAccount(it, names) },
            fallbackPolicy = newerConfirmedPolicy(snapshot.fallbackPolicies.firstOrNull()?.let { mapFallbackPolicy(it, snapshot) }),
            accountSources = snapshot.accountSources.map(::mapAccountSource),
            modelApprovalPolicies = snapshot.modelApprovalPolicies.map(::mapModelApprovalPolicy),
            designGates = snapshot.designGates.map(::mapDesignGate),
            designArtifacts = snapshot.designArtifacts.map(::mapDesignArtifact),
            planAdoptions = snapshot.planAdoptions.map(::mapPlanAdoption),
            threadReadGrants = snapshot.threadReadGrants.map(::mapThreadReadGrant),
            tabBindings = snapshot.tabBindings.map(::mapBrowserTabBinding),
            updateStatus = snapshot.updateStatus?.let(::mapUpdateStatus),
            missionRoiSummaries = snapshot.missionRoiSummaries.associate { it.missionId to mapMissionRoi(it) },
            delegationEfficiency = mapDelegationEfficiency(snapshot.delegationEfficiency),
            staleCollections = snapshot.staleCollections.toSet(),
            outboxError = snapshot.outboxError
        )
    }

    companion object {
        private const val PAGE_SIZE: UInt = 100u
        private const val TRANSCRIPT_MAX_ITEMS: UInt = 200u

        private val EMPTY_SNAPSHOT = MobileSnapshot(
            revision = 0uL,
            environmentId = "",
            connection = MobileConnectionState.Idle,
            isOffline = true,
            missions = emptyList(),
            agents = emptyList(),
            needsYou = emptyList(),
            recoveryBanner = null,
            recoveryOutcomes = emptyList(),
            accounts = emptyList(),
            fallbackPolicies = emptyList(),
            environments = emptyList(),
            outbox = emptyList(),
            outboxError = null,
            accountSources = emptyList(),
            modelApprovalPolicies = emptyList(),
            designGates = emptyList(),
            designArtifacts = emptyList(),
            planAdoptions = emptyList(),
            threadReadGrants = emptyList(),
            tabBindings = emptyList(),
            updateStatus = null,
            harnesses = emptyList(),
            missionRoiSummaries = emptyList(),
            delegationEfficiency = MobileDelegationEfficiency(
                actualTotalTokens = 0uL,
                actualInputTokens = 0uL,
                actualCachedTokens = 0uL,
                actualCostMicros = 0uL,
                hasCostData = false,
                pricedSampleCount = 0uL,
                totalSampleCount = 0uL,
                allSamplesPriced = false,
                usagePagesComplete = false,
                activeAgentCount = 0uL,
                estimatedSingleThreadTokens = 0uL,
                estimatedSingleThreadCostMicros = 0uL,
                inputTokenSavingsPct = 0u,
                plannedLaneCount = 0uL,
                plannedReviewedCount = 0uL,
                plannedFirstPassCount = 0uL,
                plannedFirstPassPct = 0u,
                plannedAvgRoundsTenths = 0u,
                adhocLaneCount = 0uL,
                adhocReviewedCount = 0uL,
                adhocFirstPassCount = 0uL,
                adhocFirstPassPct = 0u,
                adhocAvgRoundsTenths = 0u,
                resolvedSpecDecisions = 0uL,
                openSpecDecisions = 0uL,
                precodeSpecCatches = 0uL,
                deltaReviewSaves = 0uL,
                fileLockCollisions = 0uL
            ),
            staleCollections = emptyList(),
            truncated = false
        )

        fun newRequestId(): String = dev.akort.ffi.newRequestId()

        fun parseDeepLink(url: String): MobileDeepLinkTarget = dev.akort.ffi.parseDeepLink(url)

        suspend fun connect(
            mode: BackendMode,
            environmentId: String,
            principalId: String,
            deviceId: String,
            secretStore: SecureSecretStore,
            storageDir: String? = null
        ): UniFfiBridgeAdapter = withContext(Dispatchers.IO) {
            val wireMode = when (mode) {
                BackendMode.Shadow -> MobileBackendMode.Shadow
                is BackendMode.Grpc -> MobileBackendMode.Grpc(mode.endpoint)
            }
            val session = MobileSession.connect(wireMode, environmentId, principalId, deviceId, storageDir)
            val hosts = try {
                MobileHosts.open(storageDir, deviceId, principalId, deviceId, secretStore)
            } catch (error: Throwable) {
                session.closeSession()
                session.close()
                throw error
            }
            val adapter = UniFfiBridgeAdapter(mode, hosts)
            try {
                adapter.attach(session)
            } catch (error: Throwable) {
                hosts.close()
                throw error
            }
            adapter
        }

        suspend fun openHosts(
            storageDir: String?,
            deviceId: String,
            principalId: String,
            deviceLabel: String,
            secretStore: SecureSecretStore,
            initialEnvId: String? = null
        ): UniFfiBridgeAdapter = withContext(Dispatchers.IO) {
            val hosts = MobileHosts.open(storageDir, deviceId, principalId, deviceLabel, secretStore)
            val initialMode = BackendMode.Grpc(initialEnvId?.let { hosts.host(it)?.address ?: it }.orEmpty())
            val adapter = UniFfiBridgeAdapter(initialMode, hosts)
            if (initialEnvId != null) {
                try {
                    adapter.attach(hosts.connectHost(initialEnvId))
                } catch (error: Throwable) {
                    hosts.close()
                    throw error
                }
            }
            adapter
        }
    }
}

private fun ULong.toSafeLong(): Long = if (this > Long.MAX_VALUE.toULong()) Long.MAX_VALUE else toLong()

private fun ULong.toSafeInt(): Int = if (this > Int.MAX_VALUE.toULong()) Int.MAX_VALUE else toInt()

private fun UInt.toSafeInt(): Int = if (this > Int.MAX_VALUE.toUInt()) Int.MAX_VALUE else toInt()

private fun Long.toWireULong(): ULong = coerceAtLeast(0L).toULong()

private fun Int.toWireUInt(): UInt = coerceAtLeast(0).toUInt()

private fun formatAge(epochMs: Long): String {
    val seconds = ((System.currentTimeMillis() - epochMs) / 1000L).coerceAtLeast(0L)
    return when {
        seconds < 60L -> "${seconds}s ago"
        seconds < 3_600L -> "${seconds / 60L}m ago"
        seconds < 86_400L -> "${seconds / 3_600L}h ago"
        else -> "${seconds / 86_400L}d ago"
    }
}

private fun formatClock(epochMs: Long): String = SimpleDateFormat("HH:mm", Locale.getDefault()).format(Date(epochMs))

private fun mapReceipt(receipt: MobileReceipt): ReceiptRecord = ReceiptRecord(
    clientRequestId = receipt.clientRequestId,
    phase = when (receipt.phase) {
        MobileReceiptPhase.ACCEPTED -> ReceiptPhase.Accepted
        MobileReceiptPhase.COMPLETED -> ReceiptPhase.Completed
        MobileReceiptPhase.REJECTED -> ReceiptPhase.Rejected
        MobileReceiptPhase.FAILED -> ReceiptPhase.Failed
        MobileReceiptPhase.PENDING_OFFLINE -> ReceiptPhase.PendingOffline
    },
    revision = receipt.revision.toSafeLong(),
    resultId = receipt.resultId,
    issueCode = receipt.issueCode
)

private fun mapAgentState(state: MobileAgentState): AgentState = when (state) {
    MobileAgentState.RUNNING -> AgentState.Running
    MobileAgentState.WAITING -> AgentState.Waiting
    MobileAgentState.NEEDS_YOU -> AgentState.NeedsYou
    MobileAgentState.QUEUED -> AgentState.Queued
    MobileAgentState.DONE -> AgentState.Done
    MobileAgentState.FAILED -> AgentState.Failed
    MobileAgentState.STOPPED -> AgentState.Stopped
}

private fun mapOverlay(overlay: MobileReconnectingOverlay): ReconnectingOverlay = ReconnectingOverlay(
    attempt = overlay.attempt.toSafeInt(),
    probeFailingSecondsAgo = overlay.lastOkMs?.let { ((System.currentTimeMillis() - it) / 1000L).coerceAtLeast(0L) }
)

private fun mapMission(mission: MobileMission, snapshot: MobileSnapshot): MissionRow {
    val state = when {
        mission.needsYouCount > 0uL -> AgentState.NeedsYou
        mission.failedCount > 0uL -> AgentState.Failed
        mission.runningCount > 0uL -> AgentState.Running
        mission.waitingCount > 0uL -> AgentState.Waiting
        mission.queuedCount > 0uL -> AgentState.Queued
        mission.stoppedCount > 0uL -> AgentState.Stopped
        else -> AgentState.Done
    }
    val root = snapshot.agents.firstOrNull { it.id == mission.rootId }
    val active = mission.runningCount + mission.waitingCount + mission.needsYouCount + mission.queuedCount
    return MissionRow(
        id = mission.id,
        project = mission.projectId,
        title = mission.title,
        hostBadge = snapshot.environmentId,
        state = state,
        overlay = root?.overlay?.let(::mapOverlay),
        activeAgentCount = active.toSafeInt(),
        updatedLabel = mission.staleSinceMs?.let { "stale ${formatAge(it)}" } ?: "live",
        rootThreadId = root?.threadId ?: mission.rootId,
        rootAgentId = mission.rootId,
        pausePhase = mission.pausePhase
    )
}

private fun mobileSteerMethod(method: SteerMethod): MobileSteerMethod = when (method) {
    SteerMethod.SendNow -> MobileSteerMethod.SEND_NOW
    SteerMethod.SafeRestart -> MobileSteerMethod.SAFE_RESTART
}

private fun mapCapability(value: MobileCapabilitySupport): CapabilitySupport = when (value) {
    MobileCapabilitySupport.SUPPORTED -> CapabilitySupport.Supported
    MobileCapabilitySupport.PARTIAL -> CapabilitySupport.Partial
    MobileCapabilitySupport.UNAVAILABLE -> CapabilitySupport.Unavailable
    MobileCapabilitySupport.UNKNOWN -> CapabilitySupport.Unknown
}

private fun padCapabilities(fields: List<CapabilitySupport>): List<CapabilitySupport> {
    val columns = HarnessCapabilityRow.orderedColumns.size
    return fields.take(columns) + List((columns - fields.size).coerceAtLeast(0)) { CapabilitySupport.Unknown }
}

private fun mapLifecycleStatus(value: MobileAccountLifecycleStatus): AccountLifecycleStatus = when (value) {
    MobileAccountLifecycleStatus.ACTIVE -> AccountLifecycleStatus.Active
    MobileAccountLifecycleStatus.DRAINING -> AccountLifecycleStatus.Draining
    MobileAccountLifecycleStatus.COOLDOWN -> AccountLifecycleStatus.Cooldown
    MobileAccountLifecycleStatus.DISABLED -> AccountLifecycleStatus.Disabled
    MobileAccountLifecycleStatus.DISCONNECTED -> AccountLifecycleStatus.Disconnected
}

private fun mobileLifecycleStatus(value: AccountLifecycleStatus): MobileAccountLifecycleStatus = when (value) {
    AccountLifecycleStatus.Active -> MobileAccountLifecycleStatus.ACTIVE
    AccountLifecycleStatus.Draining -> MobileAccountLifecycleStatus.DRAINING
    AccountLifecycleStatus.Cooldown -> MobileAccountLifecycleStatus.COOLDOWN
    AccountLifecycleStatus.Disabled -> MobileAccountLifecycleStatus.DISABLED
    AccountLifecycleStatus.Disconnected -> MobileAccountLifecycleStatus.DISCONNECTED
}

private fun mobileDrainPolicy(value: AccountDrainPolicy): MobileAccountDrainPolicy = when (value) {
    AccountDrainPolicy.KeepPins -> MobileAccountDrainPolicy.KEEP_PINS
    AccountDrainPolicy.ForceMigratePins -> MobileAccountDrainPolicy.FORCE_MIGRATE_PINS
}

private fun mapAccount(account: MobileAccountRow, harnessNames: Map<String, String>): AccountRecord = AccountRecord(
    id = account.id,
    harnessId = account.harnessKey,
    harnessName = harnessNames[account.harnessKey] ?: account.harnessKey,
    label = account.label,
    status = mapLifecycleStatus(account.status),
    activePins = account.activePins.toSafeInt(),
    pinGeneration = account.revision.toSafeLong(),
    headroomSummary = account.health,
    resetFiveHour = account.resetsAtMs?.let { "Resets ${formatClock(it)}" } ?: "Telemetry unknown",
    resetWeekly = "Telemetry unknown",
    sampleAge = account.measuredAtMs?.let(::formatAge) ?: "unknown",
    rolloverNote = account.pendingStatus?.let { "Pending ${mapLifecycleStatus(it).displayName}" },
    localSlotsSummary = account.slotsTotal?.let { total -> "Slots ${account.slotsUsed ?: 0uL}/$total" }
)

private fun mapExecutionMode(value: MobileRouteExecutionMode): RouteExecutionMode = when (value) {
    MobileRouteExecutionMode.LOCAL_EXECUTION -> RouteExecutionMode.LocalExecution
    MobileRouteExecutionMode.REMOTE_INFERENCE -> RouteExecutionMode.RemoteInference
}

private fun mobileExecutionMode(value: RouteExecutionMode): MobileRouteExecutionMode = when (value) {
    RouteExecutionMode.LocalExecution -> MobileRouteExecutionMode.LOCAL_EXECUTION
    RouteExecutionMode.RemoteInference -> MobileRouteExecutionMode.REMOTE_INFERENCE
}

private fun mapFailback(value: MobileFailbackPolicy): FailbackPolicy = when (value) {
    MobileFailbackPolicy.NEW_AGENTS_IMMEDIATELY -> FailbackPolicy.NewAgentsImmediately
    MobileFailbackPolicy.NEXT_TURN -> FailbackPolicy.NextTurn
    MobileFailbackPolicy.MANUAL -> FailbackPolicy.Manual
}

private fun mobileFailback(value: FailbackPolicy): MobileFailbackPolicy = when (value) {
    FailbackPolicy.NewAgentsImmediately -> MobileFailbackPolicy.NEW_AGENTS_IMMEDIATELY
    FailbackPolicy.NextTurn -> MobileFailbackPolicy.NEXT_TURN
    FailbackPolicy.Manual -> MobileFailbackPolicy.MANUAL
}

private fun mapFallbackPolicy(policy: MobileFallbackPolicy, snapshot: MobileSnapshot): FallbackPolicy {
    val names = snapshot.harnesses.associate { it.harnessKey to it.displayName }
    return FallbackPolicy(
        scopeLabel = "${policy.scopeKind} · ${policy.scopeValue}",
        revision = policy.revision.toSafeLong(),
        entries = policy.entries.sortedBy { it.ordinal }.map { entry ->
            FallbackEntry(
                id = "${policy.id}:${entry.ordinal}",
                harnessId = entry.harnessKey,
                harnessDisplay = names[entry.harnessKey] ?: entry.harnessKey,
                model = entry.modelKey,
                effort = entry.effortKey.orEmpty(),
                poolLabel = entry.poolKey,
                executionMode = mapExecutionMode(entry.executionMode),
                environmentId = entry.environmentId
            )
        },
        onMacroQuota = policy.onMacroQuota,
        onProviderOutageAfterSecs = policy.onProviderOutageAfterSecs?.toSafeInt(),
        onModelError = policy.onModelError,
        onOfflineUseLocal = policy.onOfflineUseLocal,
        failbackPolicy = mapFailback(policy.failback),
        id = policy.id,
        scopeKind = policy.scopeKind,
        scopeValue = policy.scopeValue,
        primaryEnvironmentId = policy.primaryEnvironmentId,
        primaryHarnessKey = policy.primaryHarnessKey,
        primaryModelKey = policy.primaryModelKey,
        primaryPoolKey = policy.primaryPoolKey,
        primaryEffortKey = policy.primaryEffortKey,
        primaryExecutionMode = mapExecutionMode(policy.primaryExecutionMode)
    )
}

private fun mobileFallbackPolicy(policy: FallbackPolicy): MobileFallbackPolicy = MobileFallbackPolicy(
    id = policy.id,
    revision = policy.revision.toWireULong(),
    scopeKind = policy.scopeKind,
    scopeValue = policy.scopeValue,
    primaryEnvironmentId = policy.primaryEnvironmentId,
    primaryHarnessKey = policy.primaryHarnessKey,
    primaryModelKey = policy.primaryModelKey,
    primaryPoolKey = policy.primaryPoolKey,
    primaryEffortKey = policy.primaryEffortKey,
    primaryExecutionMode = mobileExecutionMode(policy.primaryExecutionMode),
    entries = policy.entries.mapIndexed { index, entry ->
        MobileFallbackEntry(
            ordinal = index.toULong(),
            environmentId = entry.environmentId ?: policy.primaryEnvironmentId,
            harnessKey = entry.harnessId,
            modelKey = entry.model,
            poolKey = entry.poolLabel,
            effortKey = entry.effort.ifBlank { null },
            executionMode = mobileExecutionMode(entry.executionMode)
        )
    },
    onMacroQuota = policy.onMacroQuota,
    onProviderOutageAfterSecs = policy.onProviderOutageAfterSecs?.coerceAtLeast(0)?.toULong(),
    onModelError = policy.onModelError,
    onOfflineUseLocal = policy.onOfflineUseLocal,
    failback = mobileFailback(policy.failbackPolicy)
)

private fun mapRecoveryOutcome(outcome: MobileRecoveryLeadOutcome): RecoveryLeadOutcome = RecoveryLeadOutcome(
    leadId = outcome.leadId,
    status = when (outcome.status) {
        MobileRecoveryOutcomeStatus.RESUMED -> RecoveryOutcomeStatus.RESUMED
        MobileRecoveryOutcomeStatus.STILL_PAUSED -> RecoveryOutcomeStatus.STILL_PAUSED
        MobileRecoveryOutcomeStatus.FAILED_RETRYABLE -> RecoveryOutcomeStatus.FAILED_RETRYABLE
        MobileRecoveryOutcomeStatus.SKIPPED -> RecoveryOutcomeStatus.SKIPPED
    },
    errorClass = outcome.errorClass,
    detail = outcome.detail
)

private fun mapResumeAll(result: MobileResumeAllResult): ResumeAllResponse = ResumeAllResponse(
    recoveryId = result.recoveryId,
    outcomes = result.outcomes.map(::mapRecoveryOutcome),
    pageInfo = PageInfo(result.nextPageToken.ifEmpty { null }, result.hasMore),
    remainingUnresolved = result.remainingUnresolved.toSafeInt()
)

private fun mapQuotaWindow(window: MobileQuotaWindow): QuotaWindowRecord = QuotaWindowRecord(
    id = window.id,
    accountKey = window.accountKey,
    windowKey = window.windowKey,
    usedFraction = window.usedFraction,
    resetsAtMs = window.resetsAtMs,
    measuredAtMs = window.measuredAtMs
)

private fun mapAccountSource(source: MobileAccountSourceRow): AccountSourceRecord = AccountSourceRecord(
    id = source.id,
    revision = source.revision.toSafeLong(),
    kind = mapSourceKind(source.kind),
    harnessKey = source.harnessKey,
    label = source.label,
    priority = source.priority.toSafeInt(),
    enabled = source.enabled,
    baseUrl = source.baseUrl,
    secretRef = source.secretRef,
    upstreamIdentity = source.upstreamIdentity,
    refreshOwner = mapRefreshOwner(source.refreshOwner),
    homePath = source.homePath,
    generation = source.generation.toSafeLong(),
    accountId = source.accountId,
    accountStatus = source.accountStatus?.let(::mapLifecycleStatus),
    inCooldown = source.inCooldown,
    activePins = source.activePins.toSafeLong(),
    window5h = source.window5h?.let(::mapQuotaWindow),
    window7d = source.window7d?.let(::mapQuotaWindow),
    quotas = source.quotas.map(::mapQuotaWindow)
)

private fun mapSourceKind(value: MobileAccountSourceKind): AccountSourceKind = when (value) {
    MobileAccountSourceKind.LOCAL -> AccountSourceKind.Local
    MobileAccountSourceKind.CLI_PROXY -> AccountSourceKind.CliProxy
    MobileAccountSourceKind.CUSTOM -> AccountSourceKind.Custom
}

private fun mapRefreshOwner(value: MobileAccountRefreshOwner): AccountRefreshOwner = when (value) {
    MobileAccountRefreshOwner.LOCAL_HARNESS -> AccountRefreshOwner.LocalHarness
    MobileAccountRefreshOwner.CLI_PROXY -> AccountRefreshOwner.CliProxy
    MobileAccountRefreshOwner.NONE -> AccountRefreshOwner.None
}

private fun mobileAccountSourceInput(input: AccountSourceInput): MobileAccountSourceInput = MobileAccountSourceInput(
    id = input.id,
    revision = input.revision.toWireULong(),
    kind = when (input.kind) {
        AccountSourceKind.Local -> MobileAccountSourceKind.LOCAL
        AccountSourceKind.CliProxy -> MobileAccountSourceKind.CLI_PROXY
        AccountSourceKind.Custom -> MobileAccountSourceKind.CUSTOM
    },
    harnessKey = input.harnessKey,
    label = input.label,
    priority = input.priority.toWireUInt(),
    enabled = input.enabled,
    baseUrl = input.baseUrl,
    secretRef = input.secretRef,
    upstreamIdentity = input.upstreamIdentity,
    refreshOwner = when (input.refreshOwner) {
        AccountRefreshOwner.LocalHarness -> MobileAccountRefreshOwner.LOCAL_HARNESS
        AccountRefreshOwner.CliProxy -> MobileAccountRefreshOwner.CLI_PROXY
        AccountRefreshOwner.None -> MobileAccountRefreshOwner.NONE
    },
    homePath = input.homePath,
    generation = input.generation.toWireULong(),
    clientKeyRef = input.clientKeyRef
)

private fun mapNeedsYouRequests(snapshot: MobileSnapshot): List<NeedsYouItem> = mapNeedsYouRows(snapshot.needsYou, snapshot)

private fun mapNeedsYouRows(rows: List<MobileNeedsYouRequest>, snapshot: MobileSnapshot): List<NeedsYouItem> {
    val projects = snapshot.missions.associate { it.id to it.projectId }
    return rows.map { request ->
        NeedsYouItem(
            requestId = request.requestId,
            project = request.missionId?.let { projects[it] }.orEmpty(),
            mission = request.missionTitle.orEmpty(),
            agent = request.agentTitle ?: request.agentRole ?: request.sourceId,
            machine = snapshot.environmentId,
            ageLabel = formatAge(request.createdAtMs),
            isBlocking = request.blocking,
            title = request.question,
            evidenceSummary = request.detail,
            options = request.options.map { NeedsYouOption(it.optionKey, it.label, it.recommended) },
            desktopOutcome = if (request.resolved) "Resolved on another device" else null,
            kind = mapNeedsYouKind(request.typedKind),
            modelApproval = request.modelApproval?.let(::mapModelApprovalDetail),
            browserOrigin = request.browserOrigin?.let(::mapBrowserOriginDetail)
        )
    }
}

private fun mapNeedsYouKind(kind: MobileNeedsYouKind): NeedsYouKind = when (kind) {
    MobileNeedsYouKind.MODEL_APPROVAL -> NeedsYouKind.ModelApproval
    MobileNeedsYouKind.BROWSER_ORIGIN -> NeedsYouKind.BrowserOrigin
    MobileNeedsYouKind.DECISION -> NeedsYouKind.Decision
    MobileNeedsYouKind.APPROVAL -> NeedsYouKind.Approval
    MobileNeedsYouKind.ESCALATION -> NeedsYouKind.Escalation
    MobileNeedsYouKind.GRANT -> NeedsYouKind.Grant
    MobileNeedsYouKind.FAILED_CI -> NeedsYouKind.FailedCi
    MobileNeedsYouKind.OTHER -> NeedsYouKind.Other
    MobileNeedsYouKind.ACTION_PROMPT -> NeedsYouKind.ActionPrompt
}

private fun mapModelApprovalBinding(binding: MobileModelApprovalBinding): ModelApprovalBindingRecord = ModelApprovalBindingRecord(
    routeSpec = binding.routeSpec,
    selectedModel = binding.selectedModel,
    reasoningEffort = binding.reasoningEffort,
    accountId = binding.accountId,
    accountGeneration = binding.accountGeneration.toSafeLong(),
    policyRevision = binding.policyRevision.toSafeLong(),
    roleKey = binding.roleKey
)

private fun mobileModelApprovalBinding(binding: ModelApprovalBindingRecord): MobileModelApprovalBinding = MobileModelApprovalBinding(
    routeSpec = binding.routeSpec,
    selectedModel = binding.selectedModel,
    reasoningEffort = binding.reasoningEffort,
    accountId = binding.accountId,
    accountGeneration = binding.accountGeneration.toWireULong(),
    policyRevision = binding.policyRevision.toWireULong(),
    roleKey = binding.roleKey
)

private fun mapModelApprovalDetail(detail: MobileModelApprovalDetail): ModelApprovalDetailRecord = ModelApprovalDetailRecord(
    roleKey = detail.roleKey,
    primaryModel = detail.primaryModel,
    binding = mapModelApprovalBinding(detail.binding)
)

private fun mapModelApprovalPolicy(policy: MobileModelApprovalPolicy): ModelApprovalPolicyRecord = ModelApprovalPolicyRecord(
    roleKey = policy.roleKey,
    modelKey = policy.modelKey,
    requireOwnerApproval = policy.requireOwnerApproval,
    minRemainingQuotaPct = policy.minRemainingQuotaPct?.toSafeInt(),
    policyRevision = policy.policyRevision.toSafeLong()
)

private fun mobileModelApprovalPolicy(policy: ModelApprovalPolicyRecord): MobileModelApprovalPolicy = MobileModelApprovalPolicy(
    roleKey = policy.roleKey,
    modelKey = policy.modelKey,
    requireOwnerApproval = policy.requireOwnerApproval,
    minRemainingQuotaPct = policy.minRemainingQuotaPct?.toWireUInt(),
    policyRevision = policy.policyRevision.toWireULong()
)

private fun mobileApprovalDecision(decision: ApprovalDecision): MobileApprovalDecision = when (decision) {
    ApprovalDecision.AllowOnce -> MobileApprovalDecision.ALLOW_ONCE
    ApprovalDecision.AllowScope -> MobileApprovalDecision.ALLOW_SCOPE
    ApprovalDecision.Deny -> MobileApprovalDecision.DENY
}

private fun mapBrowserTabBinding(binding: MobileBrowserTabBinding): BrowserTabBindingRecord = BrowserTabBindingRecord(
    id = binding.id,
    revision = binding.revision.toSafeLong(),
    actorId = binding.actorId,
    missionId = binding.missionId,
    profileId = binding.profileId,
    tabId = binding.tabId,
    frameId = binding.frameId,
    documentId = binding.documentId,
    origin = binding.origin,
    attachment = when (binding.attachment) {
        MobileBrowserTabAttachment.AKORT_TAB_GROUP -> BrowserTabAttachment.AkortTabGroup
        MobileBrowserTabAttachment.USER_ATTACHED -> BrowserTabAttachment.UserAttached
    },
    externalOriginApproval = when (binding.externalOriginApproval) {
        MobileExternalOriginApproval.NOT_REQUIRED -> ExternalOriginApproval.NotRequired
        MobileExternalOriginApproval.PENDING -> ExternalOriginApproval.Pending
        MobileExternalOriginApproval.APPROVED -> ExternalOriginApproval.Approved
        MobileExternalOriginApproval.DENIED -> ExternalOriginApproval.Denied
    }
)

private fun mapBrowserOriginDetail(detail: MobileBrowserOriginDetail): BrowserOriginDetailRecord = BrowserOriginDetailRecord(
    binding = detail.binding?.let(::mapBrowserTabBinding),
    tool = detail.tool,
    targetOrigin = detail.targetOrigin,
    summary = detail.summary
)

private fun mapAttachment(attachment: MobileAttachment): AttachmentRecord = AttachmentRecord(
    id = attachment.id,
    mediaType = attachment.mediaType,
    byteSize = attachment.byteSize.toSafeLong(),
    sha256 = attachment.sha256,
    name = attachment.name,
    width = attachment.width?.toSafeInt(),
    height = attachment.height?.toSafeInt(),
    artifactId = attachment.artifactId
)

private fun mapRouteTarget(target: MobileRouteTarget): RouteTargetRecord = RouteTargetRecord(
    environmentId = target.environmentId,
    harnessKey = target.harnessKey,
    modelKey = target.modelKey,
    poolKey = target.poolKey,
    effortKey = target.effortKey,
    executionMode = mapExecutionMode(target.executionMode)
)

private fun mobileRouteTarget(target: RouteTargetRecord): MobileRouteTarget = MobileRouteTarget(
    environmentId = target.environmentId,
    harnessKey = target.harnessKey,
    modelKey = target.modelKey,
    poolKey = target.poolKey,
    effortKey = target.effortKey,
    executionMode = mobileExecutionMode(target.executionMode)
)

private fun mobileApplyTiming(timing: ApplyTiming): MobileApplyTiming = when (timing) {
    ApplyTiming.Immediate -> MobileApplyTiming.IMMEDIATE
    ApplyTiming.NextTurn -> MobileApplyTiming.NEXT_TURN
}

private fun mapContextPolicy(policy: MobileContextPolicy): ContextPolicy = when (policy) {
    MobileContextPolicy.KEEP -> ContextPolicy.Keep
    MobileContextPolicy.COMPACT -> ContextPolicy.Compact
    MobileContextPolicy.FRESH -> ContextPolicy.Fresh
}

private fun mobileContextPolicy(policy: ContextPolicy): MobileContextPolicy = when (policy) {
    ContextPolicy.Keep -> MobileContextPolicy.KEEP
    ContextPolicy.Compact -> MobileContextPolicy.COMPACT
    ContextPolicy.Fresh -> MobileContextPolicy.FRESH
}

private fun mapHandoffNotice(notice: MobileHandoffNotice): HandoffNoticeRecord = HandoffNoticeRecord(
    fromRoute = mapRouteTarget(notice.fromRoute),
    toRoute = mapRouteTarget(notice.toRoute),
    reason = when (notice.reason) {
        MobileHandoffReason.MANUAL -> HandoffReason.Manual
        MobileHandoffReason.QUOTA -> HandoffReason.Quota
        MobileHandoffReason.OUTAGE -> HandoffReason.Outage
        MobileHandoffReason.FAILBACK -> HandoffReason.Failback
    },
    summaryStats = notice.summaryStats?.let {
        HandoffSummaryStatsRecord(it.turnsCompacted.toSafeLong(), it.tokensBefore.toSafeLong(), it.tokensAfter.toSafeLong(), it.filesTouched.toSafeLong())
    },
    cacheImpact = notice.cacheImpact?.let {
        when (it) {
            MobileCacheImpact.WARM -> CacheImpact.Warm
            MobileCacheImpact.PARTIAL -> CacheImpact.Partial
            MobileCacheImpact.COLD -> CacheImpact.Cold
        }
    },
    fromAccountKey = notice.fromAccountKey,
    toAccountKey = notice.toAccountKey,
    contextPolicy = notice.contextPolicy?.let(::mapContextPolicy),
    pinGeneration = notice.pinGeneration.toSafeLong(),
    artifactId = notice.artifactId
)

private fun mapTranscriptItem(item: MobileTranscriptItem): ThreadMessage {
    val timestamp = item.occurredAtMs?.let(::formatClock) ?: "#${item.ordinal}"
    val base = ThreadMessage(
        id = item.id,
        author = "Agent",
        roleBadge = "Agent",
        body = "",
        timestamp = timestamp,
        isDecision = false,
        isError = false,
        ordinal = item.ordinal.toSafeLong(),
        attachments = item.attachments.map(::mapAttachment)
    )
    return when (val body = item.body) {
        is MobileTranscriptBody.Text -> base.copy(
            author = body.authorLabel ?: body.authorRole ?: body.authorId,
            roleBadge = body.authorRole ?: "Agent",
            body = body.text
        )
        is MobileTranscriptBody.Tool -> base.copy(
            author = "Tool",
            roleBadge = body.toolKey,
            body = body.outcome?.let { "${body.summary} · $it" } ?: body.summary,
            isError = body.outcome?.contains("fail", ignoreCase = true) == true
        )
        is MobileTranscriptBody.Spawn -> base.copy(
            author = "Spawn",
            roleBadge = body.roleKey,
            body = body.title,
            spawnSubtreeNodeId = body.childAgentId,
            spawnLabel = body.title
        )
        is MobileTranscriptBody.Approval -> base.copy(author = "Approval", roleBadge = "Approval", body = body.summary, isDecision = true)
        is MobileTranscriptBody.Marker -> base.copy(author = "Marker", roleBadge = "Marker", body = body.label)
        is MobileTranscriptBody.Evidence -> base.copy(author = "Evidence", roleBadge = body.kind, body = body.artifactId)
        is MobileTranscriptBody.Handoff -> {
            val notice = mapHandoffNotice(body.notice)
            base.copy(
                author = "Handoff",
                roleBadge = "Handoff",
                body = "${notice.fromRoute.harnessKey} → ${notice.toRoute.harnessKey}",
                handoff = notice
            )
        }
        MobileTranscriptBody.Unknown -> base.copy(author = "Unknown", roleBadge = "Unknown")
    }
}

private fun mapDesignArtifact(artifact: MobileDesignArtifact): DesignArtifactRecord = DesignArtifactRecord(
    id = artifact.id,
    revision = artifact.revision.toSafeLong(),
    planId = artifact.planId,
    nodeId = artifact.nodeId,
    source = when (val source = artifact.source) {
        is MobileDesignArtifactSource.Path -> DesignArtifactSource.Path(source.path)
        is MobileDesignArtifactSource.ExternalRef -> DesignArtifactSource.ExternalRef(source.externalRef)
        MobileDesignArtifactSource.Unknown -> DesignArtifactSource.Unknown
    },
    contentDigest = artifact.contentDigest
)

private fun mapDesignGate(gate: MobileDesignGate): DesignGateRecord = DesignGateRecord(
    nodeId = gate.nodeId,
    missionId = gate.missionId,
    state = when (gate.state) {
        MobileDesignGateState.PENDING -> DesignGateState.Pending
        MobileDesignGateState.APPROVED -> DesignGateState.Approved
        MobileDesignGateState.REVISE -> DesignGateState.Revise
        MobileDesignGateState.WAIVED -> DesignGateState.Waived
    },
    artifact = gate.artifact?.let(::mapDesignArtifact),
    decidedBy = gate.decidedBy,
    reason = gate.reason,
    decidedAtMs = gate.decidedAtMs,
    nodeStructuralRevision = gate.nodeStructuralRevision?.toSafeLong()
)

private fun mapPlanAdoption(adoption: MobilePlanAdoption): PlanAdoptionRecord = PlanAdoptionRecord(
    agentId = adoption.agentId,
    nodeId = adoption.nodeId,
    adoptedAtSha = adoption.adoptedAtSha,
    dirtySnapshotId = adoption.dirtySnapshotId,
    adoptedAtMs = adoption.adoptedAtMs
)

private fun mapThreadReadGrant(grant: MobileThreadReadGrant): ThreadReadGrantRecord = ThreadReadGrantRecord(
    id = grant.id,
    revision = grant.revision.toSafeLong(),
    threadId = grant.threadId,
    missionId = grant.missionId,
    granteeId = grant.granteeId,
    granteeKind = when (grant.granteeKind) {
        MobileThreadReadGranteeKind.PRINCIPAL -> ThreadReadGranteeKind.Principal
        MobileThreadReadGranteeKind.AGENT -> ThreadReadGranteeKind.Agent
    },
    grantedBy = grant.grantedBy,
    createdAtMs = grant.createdAtMs,
    revokedAtMs = grant.revokedAtMs,
    revokedBy = grant.revokedBy
)

private fun mapMissionRoi(summary: MobileMissionRoiSummary): MissionRoiSummaryRecord = MissionRoiSummaryRecord(
    missionId = summary.missionId,
    observedCostMicros = summary.observedCostMicros.toSafeLong(),
    coordinatorCostMicros = summary.coordinatorCostMicros.toSafeLong(),
    routingSavingsMicros = summary.routingSavingsMicros,
    contextCounterfactualLowMicros = summary.contextCounterfactualLowMicros,
    contextCounterfactualMidMicros = summary.contextCounterfactualMidMicros,
    contextCounterfactualHighMicros = summary.contextCounterfactualHighMicros,
    compactionsObserved = summary.compactionsObserved.toSafeLong(),
    compactionsAvoided200k = summary.compactionsAvoided200k.toSafeLong(),
    specCatches = summary.specCatches.toSafeLong(),
    specSpendMicros = summary.specSpendMicros.toSafeLong(),
    repoMedianFixRoundMicros = summary.repoMedianFixRoundMicros?.toSafeLong(),
    repoFixRoundSampleCount = summary.repoFixRoundSampleCount.toSafeLong(),
    pairedDeltaReviewSavingsPct = summary.pairedDeltaReviewSavingsPct,
    fileLockConflictsPrevented = summary.fileLockConflictsPrevented.toSafeLong(),
    pairedCostMicros = summary.pairedCostMicros.toSafeLong()
)

private fun mapDelegationEfficiency(value: MobileDelegationEfficiency): DelegationEfficiencyRecord = DelegationEfficiencyRecord(
    actualTotalTokens = value.actualTotalTokens.toSafeLong(),
    actualInputTokens = value.actualInputTokens.toSafeLong(),
    actualCachedTokens = value.actualCachedTokens.toSafeLong(),
    actualCostMicros = value.actualCostMicros.toSafeLong(),
    hasCostData = value.hasCostData,
    pricedSampleCount = value.pricedSampleCount.toSafeLong(),
    totalSampleCount = value.totalSampleCount.toSafeLong(),
    allSamplesPriced = value.allSamplesPriced,
    usagePagesComplete = value.usagePagesComplete,
    activeAgentCount = value.activeAgentCount.toSafeLong(),
    estimatedSingleThreadTokens = value.estimatedSingleThreadTokens.toSafeLong(),
    estimatedSingleThreadCostMicros = value.estimatedSingleThreadCostMicros.toSafeLong(),
    inputTokenSavingsPct = value.inputTokenSavingsPct.toInt(),
    plannedLaneCount = value.plannedLaneCount.toSafeLong(),
    plannedReviewedCount = value.plannedReviewedCount.toSafeLong(),
    plannedFirstPassCount = value.plannedFirstPassCount.toSafeLong(),
    plannedFirstPassPct = value.plannedFirstPassPct.toInt(),
    plannedAvgRoundsTenths = value.plannedAvgRoundsTenths.toInt(),
    adhocLaneCount = value.adhocLaneCount.toSafeLong(),
    adhocReviewedCount = value.adhocReviewedCount.toSafeLong(),
    adhocFirstPassCount = value.adhocFirstPassCount.toSafeLong(),
    adhocFirstPassPct = value.adhocFirstPassPct.toInt(),
    adhocAvgRoundsTenths = value.adhocAvgRoundsTenths.toInt(),
    resolvedSpecDecisions = value.resolvedSpecDecisions.toSafeLong(),
    openSpecDecisions = value.openSpecDecisions.toSafeLong(),
    precodeSpecCatches = value.precodeSpecCatches.toSafeLong(),
    deltaReviewSaves = value.deltaReviewSaves.toSafeLong(),
    fileLockCollisions = value.fileLockCollisions.toSafeLong()
)

private fun mobileDocKind(kind: DocKind): MobileDocKind = when (kind) {
    DocKind.Overview -> MobileDocKind.OVERVIEW
    DocKind.Domain -> MobileDocKind.DOMAIN
    DocKind.Invariant -> MobileDocKind.INVARIANT
    DocKind.Decision -> MobileDocKind.DECISION
    DocKind.Runbook -> MobileDocKind.RUNBOOK
    DocKind.External -> MobileDocKind.EXTERNAL
}

private fun mapDocMeta(meta: MobileDocMeta): DocMetaRecord = DocMetaRecord(
    id = meta.id,
    kind = when (meta.kind) {
        MobileDocKind.OVERVIEW -> DocKind.Overview
        MobileDocKind.DOMAIN -> DocKind.Domain
        MobileDocKind.INVARIANT -> DocKind.Invariant
        MobileDocKind.DECISION -> DocKind.Decision
        MobileDocKind.RUNBOOK -> DocKind.Runbook
        MobileDocKind.EXTERNAL -> DocKind.External
    },
    title = meta.title,
    summary = meta.summary,
    ownsPaths = meta.ownsPaths,
    tags = meta.tags,
    lastVerifiedCommit = meta.lastVerifiedCommit,
    stale = meta.stale,
    staleFiles = meta.staleFiles,
    tokenEstimate = meta.tokenEstimate.toSafeLong(),
    revision = meta.revision.toSafeLong(),
    relPath = meta.relPath
)

private fun mapUpdateCandidate(candidate: MobileUpdateCandidate): UpdateCandidateRecord = UpdateCandidateRecord(
    version = candidate.version,
    sourceSha = candidate.sourceSha,
    minSchemaVersion = candidate.minSchemaVersion.toSafeInt(),
    target = candidate.target,
    sha256 = candidate.sha256,
    sizeBytes = candidate.sizeBytes.toSafeLong(),
    changelog = candidate.changelog,
    url = candidate.url
)

private fun mapUpdateStatus(status: MobileUpdateStatus): UpdateStatusRecord = UpdateStatusRecord(
    currentVersion = status.currentVersion,
    currentSourceSha = status.currentSourceSha,
    phase = when (status.phase) {
        MobileUpdatePhase.IDLE -> UpdatePhase.Idle
        MobileUpdatePhase.CHECKING -> UpdatePhase.Checking
        MobileUpdatePhase.AVAILABLE -> UpdatePhase.Available
        MobileUpdatePhase.STAGING -> UpdatePhase.Staging
        MobileUpdatePhase.STAGED -> UpdatePhase.Staged
        MobileUpdatePhase.DRAINING -> UpdatePhase.Draining
        MobileUpdatePhase.APPLYING -> UpdatePhase.Applying
        MobileUpdatePhase.ROLLED_BACK -> UpdatePhase.RolledBack
        MobileUpdatePhase.FAILED -> UpdatePhase.Failed
    },
    policy = status.policy?.let {
        UpdatePolicyRecord(
            autoCheck = it.autoCheck,
            autoStage = it.autoStage,
            channel = when (it.channel) {
                MobileUpdateChannel.STABLE -> UpdateChannel.Stable
                MobileUpdateChannel.BETA -> UpdateChannel.Beta
            },
            drainGraceSecs = it.drainGraceSecs.toSafeInt(),
            manifestUrl = it.manifestUrl
        )
    },
    available = status.available?.let(::mapUpdateCandidate),
    staged = status.staged?.let(::mapUpdateCandidate),
    progress = status.progress?.let { UpdateProgressRecord(it.downloadedBytes.toSafeLong(), it.totalBytes.toSafeLong()) },
    lastError = status.lastError,
    lastCheckedAtMs = status.lastCheckedAtMs,
    activeUpdateId = status.activeUpdateId,
    pendingTarget = status.pendingTarget?.let {
        when (it) {
            MobileUpdateApplyTarget.DESKTOP_ONLY -> UpdateApplyTarget.DesktopOnly
            MobileUpdateApplyTarget.DAEMON -> UpdateApplyTarget.Daemon
        }
    }
)

private fun mapOutboxEntry(entry: MobileOutboxEntry): PendingOutboxItem = PendingOutboxItem(
    clientRequestId = entry.clientRequestId,
    threadId = entry.threadId,
    body = entry.body,
    createdAtLabel = "Queued ${formatClock(entry.createdAtMs)}",
    environmentId = entry.environmentId,
    deviceId = entry.deviceId,
    refusedCode = entry.refusedCode,
    sendError = entry.sendError
)

private fun mapRouteMode(mode: MobileRouteMode): RouteMode = when (mode) {
    MobileRouteMode.DIRECT -> RouteMode.Direct
    MobileRouteMode.COORDINATION -> RouteMode.Coordination
    MobileRouteMode.DIRECT_PUBLIC -> RouteMode.DirectPublic
}

private fun mobileRouteMode(mode: RouteMode): MobileRouteMode = when (mode) {
    RouteMode.Direct -> MobileRouteMode.DIRECT
    RouteMode.Coordination -> MobileRouteMode.COORDINATION
    RouteMode.DirectPublic -> MobileRouteMode.DIRECT_PUBLIC
}

private fun mapRouteKind(kind: MobileRouteKind): RouteKind = when (kind) {
    MobileRouteKind.DIRECT_TLS -> RouteKind.DirectTls
    MobileRouteKind.MESH_NOISE -> RouteKind.MeshNoise
    MobileRouteKind.COORD -> RouteKind.Coord
}

private fun mapHostModes(modes: MobileHostModes): HostModesRecord = HostModesRecord(
    directEndpoint = modes.directEndpoint,
    coordinationUrl = modes.coordinationUrl,
    publicEndpoint = modes.publicEndpoint,
    publicAllowedCidrs = modes.publicAllowedCidrs,
    publicAllowsAnyAddress = modes.publicAllowsAnyAddress,
    order = modes.order.map(::mapRouteMode),
    hops = modes.hops.map { RouteHopRecord(mapRouteKind(it.kind), it.endpoint) }
)

private fun transportFor(host: MobileHost): EnvironmentTransport = when (host.modes.hops.firstOrNull()?.kind) {
    MobileRouteKind.DIRECT_TLS -> EnvironmentTransport.Lan
    MobileRouteKind.MESH_NOISE -> EnvironmentTransport.Tailscale
    MobileRouteKind.COORD -> EnvironmentTransport.SelfHostedRelay
    null -> EnvironmentTransport.Local
}

private fun mapHost(host: MobileHost): PairedHostRecord = PairedHostRecord(
    envId = host.envId,
    address = host.address,
    deviceId = host.deviceId,
    deviceFingerprint = host.deviceFingerprint,
    originFingerprint = host.originFingerprint,
    spkiFingerprint = host.spkiFingerprint,
    scopes = host.scopes,
    pairedAtMs = host.pairedAtMs,
    status = when (host.status) {
        MobileHostStatus.READY -> HostStatus.Ready
        MobileHostStatus.RECONFIRM_REQUIRED -> HostStatus.ReconfirmRequired
    },
    modes = mapHostModes(host.modes),
    retiredIntentCount = host.retiredIntentCount?.toSafeLong() ?: 0L,
    retiredIntentsUnreadable = host.retiredIntentCount == null
)

private fun mapPendingPairing(pending: MobilePendingPairing): PendingPairingRecord = PendingPairingRecord(
    pendingId = pending.pendingId,
    envId = pending.envId,
    address = pending.address,
    deviceId = pending.deviceId,
    deviceFingerprint = pending.deviceFingerprint,
    originFingerprint = pending.originFingerprint,
    spkiFingerprint = pending.spkiFingerprint,
    grantedScopes = pending.grantedScopes,
    offerExpiresAtMs = pending.offerExpiresAtMs,
    confirmByMs = pending.confirmByMs,
    originKeyChanged = pending.originKeyChanged,
    replacesExisting = pending.replacesExisting
)
