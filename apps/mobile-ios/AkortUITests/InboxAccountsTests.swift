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
        let remainingAfterFlush = await client.fetchOutbox()
        XCTAssertTrue(remainingAfterFlush.isEmpty)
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

    func testViewsInstantiateCleanly() async {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        _ = InboxView(store: store)
        _ = AccountsView(store: store)
        _ = SettingsView(store: store)
    }
}
