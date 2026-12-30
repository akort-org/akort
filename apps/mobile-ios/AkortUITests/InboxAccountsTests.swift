import SwiftUI
import XCTest
@testable import Akort

@MainActor
final class InboxAccountsTests: XCTestCase {
    func testScarceModelApprovalAndPolicyReverseState() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        let modelRequest = try XCTUnwrap(store.needsYouItems.first { $0.kind == .modelApproval })
        let detail = try XCTUnwrap(modelRequest.modelApproval)
        XCTAssertEqual(detail.roleKey, "builder")
        XCTAssertEqual(detail.binding.selectedModel, "gpt-6.3-astra")

        await store.approveModel(requestId: modelRequest.requestId, binding: detail.binding)
        XCTAssertFalse(store.needsYouItems.contains { $0.requestId == modelRequest.requestId })

        let existingPolicy = try XCTUnwrap(
            store.modelApprovalPolicies.first { $0.roleKey == "builder" && $0.modelKey == "gpt-6.3-astra" }
        )
        XCTAssertTrue(existingPolicy.requireOwnerApproval)

        // Reverse state: disable owner approval, then re-enable it cleanly
        let relaxed = ModelApprovalPolicyRecord(
            roleKey: existingPolicy.roleKey,
            modelKey: existingPolicy.modelKey,
            requireOwnerApproval: false,
            minRemainingQuotaPct: 40,
            policyRevision: existingPolicy.policyRevision
        )
        await store.saveModelApprovalPolicy(relaxed)
        let savedRelaxed = try XCTUnwrap(
            store.modelApprovalPolicies.first { $0.roleKey == "builder" && $0.modelKey == "gpt-6.3-astra" }
        )
        XCTAssertFalse(savedRelaxed.requireOwnerApproval)
        XCTAssertEqual(savedRelaxed.minRemainingQuotaPct, 40)

        let restored = ModelApprovalPolicyRecord(
            roleKey: savedRelaxed.roleKey,
            modelKey: savedRelaxed.modelKey,
            requireOwnerApproval: true,
            minRemainingQuotaPct: 25,
            policyRevision: savedRelaxed.policyRevision
        )
        await store.saveModelApprovalPolicy(restored)
        let savedRestored = try XCTUnwrap(
            store.modelApprovalPolicies.first { $0.roleKey == "builder" && $0.modelKey == "gpt-6.3-astra" }
        )
        XCTAssertTrue(savedRestored.requireOwnerApproval)
    }

    func testScarceModelDenyRemovesPendingRequest() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        let modelRequest = try XCTUnwrap(store.needsYouItems.first { $0.kind == .modelApproval })
        await store.denyModel(requestId: modelRequest.requestId)
        XCTAssertFalse(store.needsYouItems.contains { $0.requestId == modelRequest.requestId })
    }

    func testBrowserOriginApprovalUpdatesTabBindingsAndSupportsDeny() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        let browserRequest = try XCTUnwrap(store.needsYouItems.first { $0.kind == .browserOrigin })
        XCTAssertEqual(browserRequest.browserOrigin?.targetOrigin, "https://docs.example.com")
        XCTAssertEqual(store.tabBindings.first?.externalOriginApproval, .pending)

        await store.answerBrowserOriginApproval(requestId: browserRequest.requestId, decision: .allowScope)
        XCTAssertFalse(store.needsYouItems.contains { $0.requestId == browserRequest.requestId })
        XCTAssertEqual(store.tabBindings.first?.externalOriginApproval, .approved)

        // Deny reverse decision on a fresh shadow client
        let denyStore = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await denyStore.bootstrap()
        let req2 = try XCTUnwrap(denyStore.needsYouItems.first { $0.kind == .browserOrigin })
        await denyStore.answerBrowserOriginApproval(requestId: req2.requestId, decision: .deny)
        XCTAssertEqual(denyStore.tabBindings.first?.externalOriginApproval, .denied)
    }

    func testDesignGateApproveReviseWaiveReverseStatesAndThreadReadGrants() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        let gate = try XCTUnwrap(store.designGates.first { $0.nodeId == "node-map" })
        let rev = try XCTUnwrap(gate.nodeStructuralRevision)
        let artifact = try XCTUnwrap(gate.artifact)
        XCTAssertEqual(gate.state, .pending)

        await store.approveDesign(
            nodeId: gate.nodeId,
            reviewedStructuralRevision: rev,
            artifactRevision: artifact.revision,
            contentDigest: artifact.contentDigest
        )
        XCTAssertEqual(store.designGates.first { $0.nodeId == gate.nodeId }?.state, .approved)

        // Reverse state: re-open approved gate for revision, then waive
        await store.reviseDesign(
            nodeId: gate.nodeId,
            reviewedStructuralRevision: rev,
            artifactRevision: artifact.revision,
            feedback: "Need dark-mode contrast pass"
        )
        XCTAssertEqual(store.designGates.first { $0.nodeId == gate.nodeId }?.state, .revise)

        await store.waiveDesignGate(
            nodeId: gate.nodeId,
            reviewedStructuralRevision: rev,
            reason: "Deferred to next milestone"
        )
        XCTAssertEqual(store.designGates.first { $0.nodeId == gate.nodeId }?.state, .waived)

        // Thread read grant revoke + re-grant reverse state
        let initialGrant = try XCTUnwrap(store.threadReadGrants.first)
        XCTAssertNil(initialGrant.revokedAtMs)
        await store.revokeThreadReadGrant(grantId: initialGrant.id)
        XCTAssertNotNil(store.threadReadGrants.first { $0.id == initialGrant.id }?.revokedAtMs)

        let beforeRegrant = store.threadReadGrants.count
        await store.createThreadReadGrant(
            threadId: initialGrant.threadId,
            granteeId: initialGrant.granteeId,
            granteeKind: initialGrant.granteeKind
        )
        XCTAssertEqual(store.threadReadGrants.count, beforeRegrant + 1)

        // Lane inspection for plan adoption
        let inspection = await store.inspectLane(nodeId: "node-map")
        XCTAssertNotNil(inspection)
        XCTAssertEqual(inspection?.nodeId, "node-map")
    }

    func testOfflineHostBoundOutboxEditCancelAndFlush() async throws {
        let client = ShadowAkortMobileClient(mode: .shadow)
        let store = AkortMobileStore(client: client)
        await store.bootstrap()

        let threadId = try XCTUnwrap(store.missions.first?.rootThreadId)
        store.isEnvironmentDisconnected = true

        // Offline answer guard prevents silent drop
        let blockingReq = try XCTUnwrap(store.needsYouItems.first { $0.desktopOutcome == nil })
        store.submitNeedsYouAnswer(requestId: blockingReq.requestId, answer: "2 seconds")
        XCTAssertTrue(store.needsYouItems.contains { $0.requestId == blockingReq.requestId })
        XCTAssertNotNil(store.lastBridgeError)

        // Queue two offline messages bound to host/device
        await store.queueMessageAsync(threadId: threadId, text: "First queued note")
        await store.queueMessageAsync(threadId: threadId, text: "Second queued note")
        XCTAssertEqual(store.pendingOutbox.count, 2)

        let first = try XCTUnwrap(store.pendingOutbox.first)
        XCTAssertEqual(first.environmentId, "env-studio")
        await store.editOutboxEntry(clientRequestId: first.clientRequestId, newBody: "Updated queued note")
        XCTAssertEqual(
            store.pendingOutbox.first { $0.clientRequestId == first.clientRequestId }?.body,
            "Updated queued note"
        )

        let second = try XCTUnwrap(store.pendingOutbox.last)
        await store.cancelOutboxEntry(clientRequestId: second.clientRequestId)
        XCTAssertEqual(store.pendingOutbox.count, 1)

        store.isEnvironmentDisconnected = false
        await store.flushOutbox()
        XCTAssertTrue(store.pendingOutbox.isEmpty)
        let remainingAfterFlush = await client.fetchOutbox()
        XCTAssertTrue(remainingAfterFlush.isEmpty)
    }

    func testRetiredIntentsFetchEmptyDiscardAndStoreDiscardRefresh() async throws {
        let client = ShadowAkortMobileClient(mode: .shadow)
        let store = AkortMobileStore(client: client)
        await store.bootstrap()

        let fetched = try await client.fetchRetiredIntents(envId: "env-north")
        XCTAssertEqual(fetched.count, 2)
        XCTAssertEqual(Set(fetched.map(\.clientRequestId)).count, 2)
        XCTAssertTrue(fetched.allSatisfy { $0.environmentId == "env-north" })

        let storeFetched = try await store.fetchRetiredIntents(envId: "env-north")
        XCTAssertEqual(storeFetched.map(\.clientRequestId), fetched.map(\.clientRequestId))

        // Empty id list discards none, matching FFI semantics.
        let removedEmpty = await client.discardRetiredIntents(envId: "env-north", clientRequestIds: [])
        XCTAssertEqual(removedEmpty, 0)
        let afterEmpty = try await client.fetchRetiredIntents(envId: "env-north")
        XCTAssertEqual(afterEmpty.count, 2)
        let hostBefore = try XCTUnwrap(store.pairedHosts.first { $0.envId == "env-north" })
        XCTAssertGreaterThan(hostBefore.retiredIntentCount, 0)

        await store.discardRetiredIntents(envId: "env-north", clientRequestIds: [])
        XCTAssertEqual(store.pairedHosts.first { $0.envId == "env-north" }?.retiredIntentCount, hostBefore.retiredIntentCount)

        let firstId = fetched[0].clientRequestId
        let removedPartial = await client.discardRetiredIntents(envId: "env-north", clientRequestIds: [firstId])
        XCTAssertEqual(removedPartial, 1)
        let remainingAfterPartial = try await client.fetchRetiredIntents(envId: "env-north")
        XCTAssertEqual(remainingAfterPartial.count, 1)
        XCTAssertNotEqual(remainingAfterPartial.first?.clientRequestId, firstId)

        await store.discardRetiredIntents(
            envId: "env-north",
            clientRequestIds: storeFetched.map(\.clientRequestId)
        )
        let remainingFinal = try await client.fetchRetiredIntents(envId: "env-north")
        XCTAssertTrue(remainingFinal.isEmpty)
        let hostAfter = try XCTUnwrap(store.pairedHosts.first { $0.envId == "env-north" })
        XCTAssertEqual(hostAfter.retiredIntentCount, 0)
        let hostsAfter = await client.listPairedHosts()
        let clientHostAfter = try XCTUnwrap(hostsAfter.first { $0.envId == "env-north" })
        XCTAssertEqual(clientHostAfter.retiredIntentCount, 0)
    }

    func testFlushOutboxEmptiesStoreOutboxAndAnsweredRequestsStayResolved() async throws {
        let client = ShadowAkortMobileClient(mode: .shadow)
        let store = AkortMobileStore(client: client)
        await store.bootstrap()

        let threadId = try XCTUnwrap(store.missions.first?.rootThreadId)
        store.isEnvironmentDisconnected = true
        await store.queueMessageAsync(threadId: threadId, text: "Queued until reconnect")
        XCTAssertEqual(store.pendingOutbox.count, 1)

        store.isEnvironmentDisconnected = false
        await store.flushOutbox()
        XCTAssertTrue(store.pendingOutbox.isEmpty)
        let remaining = await client.fetchOutbox()
        XCTAssertTrue(remaining.isEmpty)

        let modelRequest = try XCTUnwrap(store.needsYouItems.first { $0.kind == .modelApproval })
        let binding = try XCTUnwrap(modelRequest.modelApproval).binding
        await store.approveModel(requestId: modelRequest.requestId, binding: binding)
        let afterApprove = await client.fetchNeedsYou()
        XCTAssertFalse(afterApprove.contains { $0.requestId == modelRequest.requestId })

        let browserRequest = try XCTUnwrap(store.needsYouItems.first { $0.kind == .browserOrigin })
        await store.answerBrowserOriginApproval(requestId: browserRequest.requestId, decision: .allowOnce)
        let afterBrowser = await client.fetchNeedsYou()
        XCTAssertFalse(afterBrowser.contains { $0.requestId == browserRequest.requestId })

        let denyClient = ShadowAkortMobileClient(mode: .shadow)
        let denyStore = AkortMobileStore(client: denyClient)
        await denyStore.bootstrap()
        let denyRequest = try XCTUnwrap(denyStore.needsYouItems.first { $0.kind == .modelApproval })
        await denyStore.denyModel(requestId: denyRequest.requestId)
        let afterDeny = await denyClient.fetchNeedsYou()
        XCTAssertFalse(afterDeny.contains { $0.requestId == denyRequest.requestId })
    }

    func testUnifiedAccountsPoolQuotaBarsAndMutations() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        let claudeSource = try XCTUnwrap(store.accountSources.first { $0.id == "src-claude-team" })
        XCTAssertNotNil(claudeSource.window5h)
        XCTAssertNotNil(claudeSource.window7d)
        XCTAssertEqual(InboxFormat.percentString(claudeSource.window5h?.usedFraction ?? 0), "22%")
        XCTAssertEqual(InboxFormat.percentString(claudeSource.window7d?.usedFraction ?? 0), "58%")

        // Add second claude source, toggle disable -> enable, reorder, and remove
        await store.addAccountSource(
            AccountSourceInput(
                id: "src-claude-backup",
                kind: .custom,
                harnessKey: "claude",
                label: "Backup",
                priority: 1,
                enabled: true,
                baseUrl: "https://backup.internal/v1",
                upstreamIdentity: "claude:backup",
                refreshOwner: .localHarness
            )
        )
        XCTAssertTrue(store.accountSources.contains { $0.id == "src-claude-backup" })

        await store.setAccountSourceEnabled(sourceId: "src-claude-backup", enabled: false)
        XCTAssertEqual(store.accountSources.first { $0.id == "src-claude-backup" }?.enabled, false)

        await store.setAccountSourceEnabled(sourceId: "src-claude-backup", enabled: true)
        XCTAssertEqual(store.accountSources.first { $0.id == "src-claude-backup" }?.enabled, true)

        await store.reorderAccountSources(harnessKey: "claude", sourceIds: ["src-claude-backup", "src-claude-team"])
        XCTAssertEqual(store.accountSources.first { $0.id == "src-claude-backup" }?.priority, 0)
        XCTAssertEqual(store.accountSources.first { $0.id == "src-claude-team" }?.priority, 1)

        await store.removeAccountSource(sourceId: "src-claude-backup")
        XCTAssertFalse(store.accountSources.contains { $0.id == "src-claude-backup" })

        // Reconnect reverse state after graceful drain
        let target = try XCTUnwrap(store.accounts.first { $0.id == "acct-claude-team" })
        await store.updateAccountStatus(
            harnessId: target.harnessId,
            accountId: target.id,
            status: .draining,
            drainPolicy: .keepPins
        )
        XCTAssertEqual(store.accounts.first { $0.id == target.id }?.status, .draining)
        await store.updateAccountStatus(
            harnessId: target.harnessId,
            accountId: target.id,
            status: .active,
            drainPolicy: .keepPins
        )
        XCTAssertEqual(store.accounts.first { $0.id == target.id }?.status, .active)
    }

    func testThreeModeConnectQrPairingAndHostManagement() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        // QR pairing -> verify -> confirm
        await store.beginPairingQr(qrText: "akort-pair://v1/studio-token", address: "studio-mbp.local:7443")
        let pending = try XCTUnwrap(store.pendingPairing)
        XCTAssertEqual(pending.envId, "env-studio")
        await store.confirmPairing(pendingId: pending.pendingId)
        XCTAssertNil(store.pendingPairing)
        XCTAssertTrue(store.pairedHosts.contains { $0.envId == "env-studio" })

        // Manual code pairing -> reject reverse state
        await store.beginPairingTyped(address: "north-box.local:7443", code: "ABCD-1234")
        XCTAssertNotNil(store.pendingPairing)
        await store.rejectPairing()
        XCTAssertNil(store.pendingPairing)

        // 3-mode connect: relay (coordination) enable & disable reverse state
        await store.enableCoordination(envId: "env-studio", coordinationUrl: "https://relay.akort.dev")
        var host = try XCTUnwrap(store.pairedHosts.first { $0.envId == "env-studio" })
        XCTAssertEqual(host.modes.coordinationUrl, "https://relay.akort.dev")
        XCTAssertTrue(host.modes.order.contains(.coordination))

        // Tunnel (directPublic) enable with risk acknowledgement & route order swap
        await store.enableDirectPublic(
            envId: "env-studio",
            endpoint: "studio.akort.dev:7443",
            allowedCidrs: ["100.64.0.0/10"],
            riskAcknowledged: true
        )
        host = try XCTUnwrap(store.pairedHosts.first { $0.envId == "env-studio" })
        XCTAssertEqual(host.modes.publicEndpoint, "studio.akort.dev:7443")
        XCTAssertEqual(host.modes.publicAllowedCidrs, ["100.64.0.0/10"])

        await store.setRouteOrder(envId: "env-studio", order: [.coordination, .direct, .directPublic])
        host = try XCTUnwrap(store.pairedHosts.first { $0.envId == "env-studio" })
        XCTAssertEqual(host.modes.order, [.coordination, .direct, .directPublic])

        // Reverse states: disable tunnel & disable relay
        await store.disableDirectPublic(envId: "env-studio")
        await store.disableCoordination(envId: "env-studio")
        host = try XCTUnwrap(store.pairedHosts.first { $0.envId == "env-studio" })
        XCTAssertNil(host.modes.publicEndpoint)
        XCTAssertNil(host.modes.coordinationUrl)

        // Switch & forget host
        await store.selectHost(envId: "env-studio")
        await store.forgetHost(envId: "env-studio")
        XCTAssertFalse(store.pairedHosts.contains { $0.envId == "env-studio" })
    }

    func testRoiUsageDocsMapAndDaemonUpdateControls() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        // ROI usage telemetry
        let eff = try XCTUnwrap(store.delegationEfficiency)
        XCTAssertEqual(InboxFormat.formatMicros(eff.actualCostMicros), "$1.82")
        XCTAssertEqual(eff.inputTokenSavingsPct, 27)
        await store.refreshMissionRoi(missionId: "mission-atlas")
        let atlasRoi = try XCTUnwrap(store.missionRoiSummaries["mission-atlas"])
        XCTAssertEqual(InboxFormat.formatSignedMicros(atlasRoi.routingSavingsMicros), "+$0.61")

        // Docs map: refresh, filter, search, read body + TOC, stale docs
        await store.refreshDocs(projectId: "atlas", kind: nil)
        XCTAssertEqual(store.docsIndex.count, 2)
        await store.refreshStaleDocs(projectId: "atlas")
        XCTAssertEqual(store.staleDocs.count, 1)

        let hits = await store.searchDocs(projectId: "atlas", query: "refresh", kind: .invariant)
        XCTAssertEqual(hits.count, 1)

        let tocDoc = await store.readDoc(projectId: "atlas", docId: "atlas-overview", tocOnly: true)
        if case .toc(let entries) = tocDoc?.content {
            XCTAssertFalse(entries.isEmpty)
        } else {
            XCTFail("Expected TOC content for tocOnly read")
        }

        let bodyDoc = await store.readDoc(projectId: "atlas", docId: "atlas-overview", tocOnly: false)
        if case .body(let text) = bodyDoc?.content {
            XCTAssertTrue(text.contains("Atlas overview"))
        } else {
            XCTFail("Expected body content for standard read")
        }

        // Daemon update check -> stage -> apply -> cancel reverse state + policy save
        await store.checkForUpdate()
        XCTAssertEqual(store.updateStatus?.phase, .available)
        let availableVersion = try XCTUnwrap(store.updateStatus?.available?.version)

        await store.stageUpdate(version: availableVersion)
        XCTAssertEqual(store.updateStatus?.phase, .staged)

        await store.applyUpdate(version: availableVersion, target: .daemon, drainMode: .waitActiveTurns, graceSecs: 60)
        XCTAssertEqual(store.updateStatus?.phase, .applying)

        await store.cancelUpdate(version: availableVersion)
        XCTAssertEqual(store.updateStatus?.phase, .idle)

        await store.saveUpdatePolicy(
            UpdatePolicyRecord(autoCheck: true, autoStage: true, channel: .beta, drainGraceSecs: 120, manifestUrl: nil)
        )
        XCTAssertEqual(store.updateStatus?.policy?.channel, .beta)
        XCTAssertEqual(store.updateStatus?.policy?.drainGraceSecs, 120)
    }

    func testPlanPrViewNavigationActionsAndEditQueueLifecycle() async throws {
        let client = ShadowAkortMobileClient(mode: .shadow)
        let store = AkortMobileStore(client: client)
        await store.bootstrap()

        let prTarget = try store.parseDeepLink(url: "akort://pr/pr-42")
        XCTAssertEqual(prTarget, .pr(environmentId: nil, prId: "pr-42"))
        store.focusedPrId = "pr-42"
        let route = PlanPrRoute(initialSection: .planPr, prId: "pr-42")
        XCTAssertEqual(route.id, "planPr:pr-42")

        // Plan & PR helpers filter design gates, detect unadopted plan nodes, and surface non-empty drafts.
        let mission = try XCTUnwrap(store.missions.first)
        let missionGates = PlanPrView.filteredDesignGates(
            store.designGates,
            missionId: mission.id,
            includeAllMissions: false
        )
        XCTAssertFalse(missionGates.isEmpty)

        let unadoptedBefore = PlanPrView.unadoptedPlanNodes(
            treeNodes: store.treeNodes,
            adoptions: store.planAdoptions
        )
        if let candidate = unadoptedBefore.first, let planNodeId = candidate.planNodeId {
            await store.adoptAgent(nodeId: planNodeId, agentId: candidate.id)
            XCTAssertTrue(store.planAdoptions.contains { $0.nodeId == planNodeId && $0.agentId == candidate.id })
            let unadoptedAfter = PlanPrView.unadoptedPlanNodes(
                treeNodes: store.treeNodes,
                adoptions: store.planAdoptions
            )
            XCTAssertFalse(unadoptedAfter.contains { $0.planNodeId == planNodeId })
        }

        let inspected = await store.inspectLane(nodeId: "node-map")
        XCTAssertEqual(inspected?.nodeId, "node-map")

        // Mission pause -> resume reverse state wired from Plan & PR context strip.
        let paused = await store.pauseMission(missionId: mission.id)
        XCTAssertTrue(paused)
        let resumed = await store.resumeMission(missionId: mission.id)
        XCTAssertTrue(resumed)

        // Edit queue & saved drafts lifecycle.
        store.updateDraft(store.composerDraft(threadId: mission.rootThreadId).token, text: "  Check PR checks before merge  ")
        store.updateDraft(store.composerDraft(threadId: "thread-empty").token, text: "   ")
        let drafts = PlanPrView.nonEmptyDrafts(store.draftsByThread)
        XCTAssertEqual(drafts.count, 1)
        XCTAssertEqual(drafts.first?.threadId, mission.rootThreadId)
        XCTAssertEqual(drafts.first?.body, "Check PR checks before merge")

        store.isEnvironmentDisconnected = true
        await store.queueMessageAsync(threadId: mission.rootThreadId, text: "Queued from PlanPrView")
        XCTAssertEqual(store.pendingOutbox.count, 1)
        let queued = try XCTUnwrap(store.pendingOutbox.first)
        await store.editOutboxEntry(clientRequestId: queued.clientRequestId, newBody: "Edited from PlanPrView")
        XCTAssertEqual(store.pendingOutbox.first?.body, "Edited from PlanPrView")

        store.isEnvironmentDisconnected = false
        await store.flushOutbox()
        XCTAssertTrue(store.pendingOutbox.isEmpty)

        _ = PlanPrView(store: store, initialSection: .planPr, focusedPrId: "pr-42")
        _ = PlanPrView(store: store, initialSection: .editQueue)
    }

    func testSettingsRealRevokeDeviceAndNineCapabilityColumnsWithLowMemory() async throws {
        let client = ShadowAkortMobileClient(mode: .shadow)
        let store = AkortMobileStore(client: client)
        await store.bootstrap()

        // Paired devices list loads from listDevicesPage and supports real RevokeDevice.
        let initialDevice = try XCTUnwrap(store.pairedDevices.first { $0.id == "ios-local" })
        XCTAssertFalse(initialDevice.revoked)

        let revokedOk = await store.revokeDevice(deviceId: initialDevice.id)
        XCTAssertTrue(revokedOk)
        let revokedDevice = try XCTUnwrap(store.pairedDevices.first { $0.id == initialDevice.id })
        XCTAssertTrue(revokedDevice.revoked)

        // Unknown device surfaces rejection error cleanly.
        let missingOk = await store.revokeDevice(deviceId: "device-nonexistent")
        XCTAssertFalse(missingOk)
        XCTAssertNotNil(store.lastBridgeError)

        // Offline revoke fails closed and reports bridge error.
        await client.setOffline(true)
        let offlineOk = await store.revokeDevice(deviceId: initialDevice.id)
        XCTAssertFalse(offlineOk)
        XCTAssertNotNil(store.lastBridgeError)
        await client.setOffline(false)

        // Capability matrix exposes all 9 columns ending with "Low memory".
        XCTAssertEqual(HarnessCapabilityRow.allOrderedColumns.count, 9)
        XCTAssertEqual(HarnessCapabilityRow.allOrderedColumns.last, "Low memory")

        let localNineFieldRow = HarnessCapabilityRow(
            id: "local-v1",
            name: "Local /v1",
            statusLabel: "Connected",
            fields: [
                .supported, .supported, .partial, .partial,
                .partial, .supported, .unavailable, .partial, .supported
            ]
        )
        let localEntries = SettingsView.capabilityEntries(for: localNineFieldRow)
        XCTAssertEqual(localEntries.count, 9)
        XCTAssertEqual(localEntries[8].column, "Low memory")
        XCTAssertEqual(localEntries[8].support, .supported)

        let claudeNineFieldRow = HarnessCapabilityRow(
            id: "claude",
            name: "Claude",
            statusLabel: "Connected",
            fields: [
                .supported, .supported, .supported, .supported,
                .supported, .supported, .supported, .supported, .unavailable
            ]
        )
        let claudeEntries = SettingsView.capabilityEntries(for: claudeNineFieldRow)
        XCTAssertEqual(claudeEntries.count, 9)
        XCTAssertEqual(claudeEntries[8].column, "Low memory")
        XCTAssertEqual(claudeEntries[8].support, .unavailable)

        // Rows with only 8 fields still render the 9th "Low memory" column as .unknown instead of truncating.
        let legacyEightFieldRow = try XCTUnwrap(store.capabilities.first)
        let legacyEntries = SettingsView.capabilityEntries(for: legacyEightFieldRow)
        XCTAssertEqual(legacyEntries.count, 9)
        XCTAssertEqual(legacyEntries[8].column, "Low memory")
        XCTAssertEqual(legacyEntries[8].support, .unknown)
    }

    func testRealBridgeModeVsExplicitShadowModeExpectations() async {
        // Explicit shadow client for tests sets isUsingShadowBackend and loads shadow fixtures.
        let shadowStore = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        XCTAssertEqual(shadowStore.backendMode, .shadow)
        XCTAssertTrue(shadowStore.isUsingShadowBackend)
        XCTAssertTrue(shadowStore.hasActiveSession)

        // Real paired/gRPC unavailable fallback never silently falls back to shadow fixtures.
        let unavailablePaired = AkortMobileStore(
            client: UnavailableAkortMobileClient(
                mode: .paired,
                errorMessage: "No paired host connected"
            )
        )
        XCTAssertEqual(unavailablePaired.backendMode, .paired)
        XCTAssertFalse(unavailablePaired.isUsingShadowBackend)
        XCTAssertFalse(unavailablePaired.hasActiveSession)
        XCTAssertTrue(unavailablePaired.isEnvironmentDisconnected)
        XCTAssertEqual(unavailablePaired.lastBridgeError, "No paired host connected")

        await unavailablePaired.bootstrap()
        XCTAssertTrue(unavailablePaired.missions.isEmpty)
        XCTAssertTrue(unavailablePaired.pairedDevices.isEmpty)
        XCTAssertTrue(unavailablePaired.capabilities.isEmpty)
        XCTAssertTrue(unavailablePaired.designGates.isEmpty)

        let revokeResult = await unavailablePaired.revokeDevice(deviceId: "ios-local")
        XCTAssertFalse(revokeResult)
        XCTAssertNotNil(unavailablePaired.lastBridgeError)

        _ = AkortRootShell(
            store: unavailablePaired,
            selectedTab: .constant(.missions),
            activePlanPrRoute: .constant(PlanPrRoute(initialSection: .planPr, prId: nil))
        )
    }

    func testViewsInstantiateCleanly() async {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        _ = AkortRootShell(store: store, selectedTab: .constant(.missions))
        _ = InboxView(store: store)
        _ = AccountsView(store: store)
        _ = SettingsView(store: store)
        _ = PlanPrView(store: store)
    }
}
