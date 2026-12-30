import XCTest
@testable import Akort

@MainActor
final class ChatTests: XCTestCase {
    func testLiveTranscriptStreamingAndOutboxLifecycle() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        let atlas = try XCTUnwrap(store.missions.first { $0.id == "mission-atlas" })
        await store.openThread(threadId: atlas.rootThreadId)
        XCTAssertEqual(store.focusedThreadId, atlas.rootThreadId)

        let initialMessages = try XCTUnwrap(store.messagesByThread[atlas.rootThreadId])
        XCTAssertEqual(initialMessages.map(\.ordinal), [1, 2, 3])
        XCTAssertEqual(initialMessages[1].attachments.first?.artifactId, "art-atlas-log-92")
        XCTAssertNotNil(initialMessages[2].handoff)

        // Online send appends via AkortBridge
        await store.queueMessageAsync(threadId: atlas.rootThreadId, text: "Verify live streaming chunk")
        let afterOnline = try XCTUnwrap(store.messagesByThread[atlas.rootThreadId])
        XCTAssertEqual(afterOnline.count, initialMessages.count + 1)
        XCTAssertEqual(afterOnline.last?.body, "Verify live streaming chunk")

        // Offline queue isolates message in outbox and supports edit + cancel
        store.isEnvironmentDisconnected = true
        await store.queueMessageAsync(threadId: atlas.rootThreadId, text: "Offline draft note")
        XCTAssertEqual(store.pendingOutbox.count, 1)
        let queued = try XCTUnwrap(store.pendingOutbox.first)
        XCTAssertEqual(queued.body, "Offline draft note")

        await store.editOutboxEntry(clientRequestId: queued.clientRequestId, newBody: "Updated offline note")
        XCTAssertEqual(store.pendingOutbox.first?.body, "Updated offline note")

        await store.cancelOutboxEntry(clientRequestId: queued.clientRequestId)
        XCTAssertTrue(store.pendingOutbox.isEmpty)

        await store.closeThread(threadId: atlas.rootThreadId)
        XCTAssertNil(store.focusedThreadId)
    }

    func testQueueingForAnUnknownMissionShowsAnErrorAndKeepsTheDraft() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        store.isEnvironmentDisconnected = true
        store.updateDraft(store.composerDraft(threadId: "thread-unknown").token, text: "Nobody owns this")

        await store.queueMessageAsync(threadId: "thread-unknown", text: "Nobody owns this")
        XCTAssertTrue(store.pendingOutbox.isEmpty)
        XCTAssertNotNil(store.lastBridgeError)
        XCTAssertEqual(store.draftsByThread["thread-unknown"], "Nobody owns this")
    }

    func testTwoTapsOnOneDraftQueueItOnce() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        store.isEnvironmentDisconnected = true
        let threadId = try XCTUnwrap(store.missions.first?.rootThreadId)
        store.updateDraft(store.composerDraft(threadId: threadId).token, text: "Only once")

        let shown = store.composerDraft(threadId: threadId)
        let claim = try XCTUnwrap(store.claimDraft(shown.token, text: shown.text))
        XCTAssertEqual(store.draftsByThread[threadId], "")
        XCTAssertNil(store.claimDraft(shown.token, text: shown.text))

        let isTaken = await store.queueDraft(claim)
        XCTAssertTrue(isTaken)
        XCTAssertEqual(store.pendingOutbox.map(\.clientRequestId), [claim.requestId])
        XCTAssertNil(store.claimDraft(shown.token, text: shown.text), "a settled claim does not revive its token")
        XCTAssertEqual(store.draftsByThread[threadId], "")
    }

    func testADraftStaysWithTheHostItWasWrittenFor() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        store.updateDraft(store.composerDraft(threadId: "thread-unknown").token, text: "For the studio")
        let shown = store.composerDraft(threadId: "thread-unknown")
        let claim = try XCTUnwrap(store.claimDraft(shown.token, text: shown.text))

        await store.selectHost(envId: "env-north")
        let isTaken = await store.queueDraft(claim)
        XCTAssertFalse(isTaken)
        XCTAssertNil(store.draftsByThread["thread-unknown"])

        await store.selectHost(envId: "env-studio")
        XCTAssertEqual(store.draftsByThread["thread-unknown"], "For the studio")
    }

    func testAStaleTokenIsRefusedAndLateTypingGoesToItsOwnHost() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        let threadId = try XCTUnwrap(store.missions.first?.rootThreadId)
        store.updateDraft(store.composerDraft(threadId: threadId).token, text: "For the studio")
        let studio = store.composerDraft(threadId: threadId)

        await store.selectHost(envId: "env-north")
        XCTAssertNil(store.claimDraft(studio.token, text: studio.text))
        XCTAssertNotNil(store.lastBridgeError)
        XCTAssertNil(store.draftsByThread[threadId])
        store.updateDraft(studio.token, text: "Typed for the studio")
        XCTAssertNil(store.draftsByThread[threadId])

        await store.selectHost(envId: "env-studio")
        XCTAssertEqual(store.draftsByThread[threadId], "Typed for the studio")
        XCTAssertNil(store.claimDraft(studio.token, text: studio.text))
    }

    func testDraftsAreStoredInTheOrderOfTheTaps() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        store.isEnvironmentDisconnected = true
        let threadId = try XCTUnwrap(store.missions.first?.rootThreadId)
        var deliveries: [Task<Bool, Never>] = []
        for (thread, text) in [("thread-unknown", "refused"), (threadId, "first"), (threadId, "second"), (threadId, "third")] {
            let token = store.composerDraft(threadId: thread).token
            let claim = try XCTUnwrap(store.claimDraft(token, text: text))
            deliveries.append(store.startQueueing(claim))
        }
        var taken: [Bool] = []
        for delivery in deliveries {
            taken.append(await delivery.value)
        }
        XCTAssertEqual(taken, [false, true, true, true])
        XCTAssertEqual(store.pendingOutbox.map(\.body), ["first", "second", "third"])
    }

    func testInertRichMediaBlocksHostileMarkupWhilePreservingRealTranscriptProse() {
        let mixedMarkdown = """
        # Release Check
        I updated the `<svg>` icon and fixed the `<input>` bug with `a  b` spacing.
        Returned Promise<Object> from loader.
        Updated file: src/main.rs with clean telemetry.
        Opened the [PR](https://example.com/pull/12) and verified the build.
        - [x] Checklist done ![tracker](https://evil.example/tracker.png)
        ![ref-img][hero]
        See <https://docs.example.com/spec> for notes.
        <script>
        window.location = "https://evil.example/steal";
        </script>
        <iframe src="https://evil.example/embed"></iframe>
        ![local](file:///etc/passwd)
        [bridge](akort://daemon/execute)
        javascript:alert(1)
        ```diff
        @@ -1,2 +1,2 @@
        -oldLine()
        +newLine()
        ```
        ```swift
        let safe = true
        ```
        """

        let blocks = InertRichMediaParser.parse(mixedMarkdown)

        XCTAssertTrue(blocks.contains { block in
            if case .heading(_, 1, "Release Check") = block { return true }
            return false
        })

        let paragraphTexts: [String] = blocks.compactMap { block in
            if case .paragraph(_, let text) = block { return text }
            return nil
        }
        let allParagraphText = paragraphTexts.joined(separator: "\n")

        // Real prose containing inline code, double spaces in backticks, generics, English "file:", markdown links, and checklist prefix MUST survive intact.
        XCTAssertTrue(allParagraphText.contains("I updated the `<svg>` icon and fixed the `<input>` bug with `a  b` spacing."))
        XCTAssertTrue(allParagraphText.contains("Returned Promise<Object> from loader."))
        XCTAssertTrue(allParagraphText.contains("Updated file: src/main.rs with clean telemetry."))
        XCTAssertTrue(allParagraphText.contains("Opened the PR and verified the build."))
        XCTAssertTrue(allParagraphText.contains("- [x] Checklist done"))

        // Long minified JSON line, `<` flood with trailing `>`, and repeated unclosed `<svg>` must all stay linear.
        let longJsonLine = String(repeating: "{\"k\":\"v\"},", count: 2000)
        let angleFlood = String(repeating: "<", count: 8000) + ">"
        let repeatedUnclosedSvg = "prefix " + String(repeating: "<svg>", count: 2000)

        let clock = ContinuousClock()
        var longBlocks: [InertContentBlock] = []
        var angleBlocks: [InertContentBlock] = []
        var svgBlocks: [InertContentBlock] = []
        let elapsed = clock.measure {
            longBlocks = InertRichMediaParser.parse(longJsonLine)
            angleBlocks = InertRichMediaParser.parse(angleFlood)
            svgBlocks = InertRichMediaParser.parse(repeatedUnclosedSvg)
        }

        XCTAssertLessThan(elapsed, .seconds(2))
        XCTAssertEqual(longBlocks.count, 1)
        if case .paragraph(_, let text) = longBlocks[0] {
            XCTAssertEqual(text.count, longJsonLine.count)
        } else {
            XCTFail("Expected single paragraph block for long JSON line")
        }
        XCTAssertFalse(angleBlocks.isEmpty)
        XCTAssertTrue(svgBlocks.contains { block in
            if case .blockedMedia(_, .scriptOrActiveHtml, "<svg>") = block { return true }
            return false
        })

        // Multi-line script body must never leak into any rendered paragraph.
        XCTAssertFalse(allParagraphText.contains("window.location"))
        XCTAssertFalse(allParagraphText.contains("alert(1)"))

        // Links and autolinks produce inert non-clickable chips.
        let inertTargets: [String] = blocks.compactMap { block in
            if case .inertLink(_, _, let target) = block { return target }
            return nil
        }
        XCTAssertTrue(inertTargets.contains("https://example.com/pull/12"))
        XCTAssertTrue(inertTargets.contains("https://docs.example.com/spec"))

        // Hostile tags, images, local files, app-bridge URIs, and scripts are blocked.
        let blockedReasons: [InertMediaBlockReason] = blocks.compactMap { block in
            if case .blockedMedia(_, let reason, _) = block {
                return reason
            }
            return nil
        }
        XCTAssertTrue(blockedReasons.contains(.scriptOrActiveHtml))
        XCTAssertTrue(blockedReasons.contains(.externalNetworkUri))
        XCTAssertTrue(blockedReasons.contains(.localFileUri))
        XCTAssertTrue(blockedReasons.contains(.appBridgeUri))
        XCTAssertTrue(blockedReasons.contains(.unsupportedScheme))

        // Code and diff blocks render natively and inertly.
        XCTAssertTrue(blocks.contains { block in
            if case .diffBlock(_, let lines) = block {
                return lines.contains(where: { $0.kind == .addition }) && lines.contains(where: { $0.kind == .deletion })
            }
            return false
        })
        XCTAssertTrue(blocks.contains { block in
            if case .codeBlock(_, "swift", "let safe = true") = block { return true }
            return false
        })
    }

    func testInertRichMediaAngleTagRunsScaleLinearly() {
        let smallTagRun = String(repeating: "<a", count: 1000) + ">"
        let largeTagRun = String(repeating: "<a", count: 4000) + ">"
        let smallAttrRun = String(repeating: "<foo ", count: 500) + ">"
        let largeAttrRun = String(repeating: "<foo ", count: 2000) + ">"

        _ = InertRichMediaParser.parse(smallTagRun)
        _ = InertRichMediaParser.parse(smallAttrRun)

        let clock = ContinuousClock()
        let smallElapsed = clock.measure {
            _ = InertRichMediaParser.parse(smallTagRun)
            _ = InertRichMediaParser.parse(smallAttrRun)
        }
        let largeElapsed = clock.measure {
            _ = InertRichMediaParser.parse(largeTagRun)
            _ = InertRichMediaParser.parse(largeAttrRun)
        }

        func milliseconds(_ duration: Duration) -> Double {
            let components = duration.components
            return Double(components.seconds) * 1000.0 + Double(components.attoseconds) / 1e15
        }

        let smallMs = milliseconds(smallElapsed)
        let largeMs = milliseconds(largeElapsed)
        XCTAssertLessThan(largeMs, max(smallMs * 8.0, 300.0))
        XCTAssertLessThan(largeMs, 1500.0)

        let largeTagBlocks = InertRichMediaParser.parse(largeTagRun)
        let largeAttrBlocks = InertRichMediaParser.parse(largeAttrRun)
        XCTAssertEqual(largeTagBlocks.count, 1)
        if case .paragraph(_, let text) = largeTagBlocks[0] {
            XCTAssertEqual(text, largeTagRun)
        } else {
            XCTFail("Expected repeated <a run to fall through as a paragraph")
        }
        XCTAssertEqual(largeAttrBlocks.count, 1)
        if case .paragraph(_, let text) = largeAttrBlocks[0] {
            XCTAssertEqual(text, largeAttrRun)
        } else {
            XCTFail("Expected repeated <foo run to fall through as a paragraph")
        }
    }

    func testInertRichMediaCapsAndDeduplicatesBlockedNotices() {
        let hostileLine = "start "
            + String(repeating: "<img src=x>", count: 2500)
            + String(repeating: "javascript:alert(1) ", count: 3000)
            + "end"
        let blocks = InertRichMediaParser.parse(hostileLine)
        let blockedCount = blocks.filter { block in
            if case .blockedMedia(_, _, _) = block { return true }
            return false
        }.count
        XCTAssertLessThanOrEqual(blockedCount, InertRichMediaParser.maxBlockedNoticesPerMessage)

        let paragraphText = blocks.compactMap { block -> String? in
            if case .paragraph(_, let text) = block { return text }
            return nil
        }.joined(separator: "\n")
        XCTAssertTrue(paragraphText.contains("start"))
        XCTAssertTrue(paragraphText.contains("end"))
        XCTAssertFalse(paragraphText.contains("<img"))
        XCTAssertFalse(paragraphText.contains("javascript:"))
        XCTAssertFalse(paragraphText.contains("alert(1)"))
    }

    func testArtifactBytePixelAndCodecCapsAndAuthorizedFetch() async throws {
        // Policy enforces byte cap, single-dimension cap (4096), total pixel cap (12 MP), and excludes active SVG images.
        let oversizedBytes = AttachmentRecord(
            id: "att-huge",
            mediaType: "image/png",
            byteSize: maxMobileArtifactBytes + 1,
            sha256: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            name: "huge.png",
            width: 800,
            height: 600,
            artifactId: "art-huge"
        )
        XCTAssertEqual(InertMediaPolicy.validateAttachment(oversizedBytes), .exceedsByteCap)

        let oversizedWidth = AttachmentRecord(
            id: "att-wide",
            mediaType: "image/png",
            byteSize: 2048,
            sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            name: "wide.png",
            width: 4097,
            height: 1,
            artifactId: "art-wide"
        )
        XCTAssertEqual(InertMediaPolicy.validateAttachment(oversizedWidth), .exceedsPixelCap)

        // 4000 x 3500 = 14,000,000 > 12,000,000 total pixel cap even though both dimensions <= 4096.
        XCTAssertEqual(
            InertMediaPolicy.validateDecodedImageDimensions(width: 4000, height: 3500),
            .exceedsPixelCap
        )
        XCTAssertNil(InertMediaPolicy.validateDecodedImageDimensions(width: 2000, height: 1500))

        // Real PNG header bytes with oversized dimensions (4097x1 and 4000x3500) must be blocked before decode.
        let oversizedPng4097 = Self.makePngHeaderData(width: 4097, height: 1)
        XCTAssertEqual(
            InertArtifactImageDecoder.inspectAndValidate(data: oversizedPng4097, mediaType: "image/png"),
            .blocked(.exceedsPixelCap)
        )
        let oversizedPng14MP = Self.makePngHeaderData(width: 4000, height: 3500)
        XCTAssertEqual(
            InertArtifactImageDecoder.inspectAndValidate(data: oversizedPng14MP, mediaType: "image/png"),
            .blocked(.exceedsPixelCap)
        )

        // Mislabelled TIFF magic bytes declared as image/png must be blocked by codec allowlist.
        let tiffMagic = Data([0x49, 0x49, 0x2A, 0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00])
        XCTAssertEqual(
            InertArtifactImageDecoder.inspectAndValidate(data: tiffMagic, mediaType: "image/png"),
            .blocked(.unsupportedMediaType)
        )

        let missingDigest = AttachmentRecord(
            id: "att-nosha",
            mediaType: "image/png",
            byteSize: 128,
            sha256: "",
            name: "nosha.png",
            width: 64,
            height: 64,
            artifactId: "art-nosha"
        )
        XCTAssertEqual(InertMediaPolicy.validateAttachment(missingDigest), .missingIntegrity)

        XCTAssertFalse(InertMediaPolicy.isSupportedImageMediaType("image/svg+xml"))
        XCTAssertTrue(InertMediaPolicy.isTextPreviewMediaType("image/svg+xml"))
        XCTAssertEqual(
            InertArtifactImageDecoder.inspectAndValidate(data: Data("<svg></svg>".utf8), mediaType: "image/svg+xml"),
            .blocked(.unsupportedMediaType)
        )

        // Unknown binary design extensions must NOT be classified as text/plain.
        XCTAssertEqual(DesignPreviewCardView.inferredMediaType(for: "designs/model.fig"), "application/octet-stream")
        XCTAssertEqual(DesignPreviewCardView.inferredMediaType(for: "designs/map-view.png"), "image/png")

        // Authorized fetch via AkortBridge succeeds for valid digest and enforces caps/digest mismatch.
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        let expectedSha = "bc0df7a45b2da0e074e0597cafeebfbfa5bd32feeef3e80da256de7b67f3cd32"
        let fetched = try await store.fetchArtifact(
            artifactId: "art-atlas-log-92",
            expectedSha256: expectedSha,
            maxBytes: InertMediaPolicy.maxArtifactBytes
        )
        XCTAssertEqual(fetched.totalBytes, 32)
        XCTAssertEqual(String(decoding: fetched.bytes, as: UTF8.self), "AKORT-ATLAS-LOG-92-TILE-DIFF-503")

        do {
            _ = try await store.fetchArtifact(artifactId: "art-atlas-log-92", expectedSha256: expectedSha, maxBytes: 8)
            XCTFail("Expected artifactTooLarge when maxBytes is below artifact size")
        } catch let error as AkortBridgeError {
            if case .artifactTooLarge = error {
                // Expected
            } else {
                XCTFail("Unexpected bridge error: \(error)")
            }
        }

        do {
            _ = try await store.fetchArtifact(artifactId: "art-atlas-log-92", expectedSha256: "0000", maxBytes: 1024)
            XCTFail("Expected conflict error on SHA-256 digest mismatch")
        } catch let error as AkortBridgeError {
            if case .conflict = error {
                // Expected
            } else {
                XCTFail("Unexpected bridge error: \(error)")
            }
        }
    }

    func testDesignPreviewApproveReviseWaiveAndStaleRevisionGuard() async throws {
        // Test Approve transition
        let approveStore = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await approveStore.bootstrap()
        let initialGate = try XCTUnwrap(approveStore.designGates.first { $0.nodeId == "node-map" })
        let artifact = try XCTUnwrap(initialGate.artifact)
        let structuralRev = try XCTUnwrap(initialGate.nodeStructuralRevision)
        XCTAssertEqual(initialGate.state, .pending)
        XCTAssertTrue(initialGate.canDecide)

        // Stale structural revision must not mutate gate state
        await approveStore.approveDesign(
            nodeId: initialGate.nodeId,
            reviewedStructuralRevision: structuralRev + 99,
            artifactRevision: artifact.revision,
            contentDigest: artifact.contentDigest
        )
        XCTAssertEqual(approveStore.designGates.first { $0.nodeId == "node-map" }?.state, .pending)

        // Matching revision approves gate
        await approveStore.approveDesign(
            nodeId: initialGate.nodeId,
            reviewedStructuralRevision: structuralRev,
            artifactRevision: artifact.revision,
            contentDigest: artifact.contentDigest
        )
        let approvedGate = try XCTUnwrap(approveStore.designGates.first { $0.nodeId == "node-map" })
        XCTAssertEqual(approvedGate.state, .approved)
        XCTAssertEqual(approvedGate.decidedBy, "Owner")

        // Test Revise transition
        let reviseStore = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await reviseStore.bootstrap()
        await reviseStore.reviseDesign(
            nodeId: initialGate.nodeId,
            reviewedStructuralRevision: structuralRev,
            artifactRevision: artifact.revision,
            feedback: "Increase pin cluster contrast to 4.5:1"
        )
        let revisedGate = try XCTUnwrap(reviseStore.designGates.first { $0.nodeId == "node-map" })
        XCTAssertEqual(revisedGate.state, .revise)
        XCTAssertEqual(revisedGate.reason, "Increase pin cluster contrast to 4.5:1")

        // Test Waive transition
        let waiveStore = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await waiveStore.bootstrap()
        await waiveStore.waiveDesignGate(
            nodeId: initialGate.nodeId,
            reviewedStructuralRevision: structuralRev,
            reason: "Backend-only telemetry adjustment"
        )
        let waivedGate = try XCTUnwrap(waiveStore.designGates.first { $0.nodeId == "node-map" })
        XCTAssertEqual(waivedGate.state, .waived)
        XCTAssertEqual(waivedGate.reason, "Backend-only telemetry adjustment")
    }

    func testRouteTargetEffortMappingAndPlanNodeResolver() async throws {
        // FallbackEntry display value "default" MUST map back to nil effortKey on the wire.
        let localEntry = FallbackEntry(
            id: "fb-4",
            harnessId: "local-v1",
            harnessDisplay: "Local /v1",
            model: "Qwen4-35B-A3B",
            effort: "default",
            poolLabel: "Studio GPU",
            executionMode: .localExecution,
            environmentId: "env-studio"
        )
        let localTarget = RouteTargetMapper.routeTarget(from: localEntry)
        XCTAssertNil(localTarget.effortKey)
        XCTAssertEqual(localTarget.harnessKey, "local-v1")

        let highEntry = FallbackEntry(
            id: "fb-1",
            harnessId: "claude",
            harnessDisplay: "Claude",
            model: "Claude Opus",
            effort: "high",
            poolLabel: "Team"
        )
        XCTAssertEqual(RouteTargetMapper.routeTarget(from: highEntry).effortKey, "high")

        // PlanNodeResolver distinguishes adopted agents from unadopted agents instead of fabricating IDs.
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        XCTAssertEqual(PlanNodeResolver.planNodeId(forAgentId: "node-map", in: store), "node-map")
        XCTAssertNil(PlanNodeResolver.planNodeId(forAgentId: "agent-unadopted-999", in: store))
        XCTAssertEqual(PlanNodeResolver.agentId(forThreadId: "thread-atlas-root", in: store), "node-root")
        XCTAssertNil(PlanNodeResolver.agentId(forThreadId: "thread-unknown", in: store))
    }

    func testTreeNodePlanNodeIdResolvesFromRowEvenWithoutPlanAdoptions() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        store.planAdoptions = []

        XCTAssertEqual(store.treeNodes.first { $0.id == "node-map" }?.planNodeId, "node-map")
        XCTAssertEqual(store.treeNodes.first { $0.id == "node-location" }?.planNodeId, "node-location")
        XCTAssertEqual(store.treeNodes.first { $0.id == "node-cluster" }?.planNodeId, "node-cluster")
        XCTAssertNil(store.treeNodes.first { $0.id == "node-socket" }?.planNodeId)

        XCTAssertEqual(PlanNodeResolver.planNodeId(forAgentId: "node-map", in: store), "node-map")
        XCTAssertEqual(PlanNodeResolver.planNodeId(forAgentId: "node-location", in: store), "node-location")
        XCTAssertEqual(PlanNodeResolver.planNodeId(forAgentId: "node-cluster", in: store), "node-cluster")
        XCTAssertNil(PlanNodeResolver.planNodeId(forAgentId: "node-socket", in: store))
        XCTAssertNil(PlanNodeResolver.planNodeId(forAgentId: "agent-unadopted-999", in: store))
    }

    func testMissionsTreeOutlineLaneInspectionAndContextHandoff() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        // Missions & Tree outline structure
        await store.selectMission("mission-atlas")
        XCTAssertEqual(store.selectedMissionId, "mission-atlas")
        XCTAssertTrue(store.treeNodes.contains { $0.id == "node-tile-cache" && $0.foldedCount == 118 })
        XCTAssertTrue(store.treeNodes.contains { $0.depth > AkortMetrics.treeMaxVisibleDepth })

        // Context Handoff notice on Atlas root thread
        let handoff = try XCTUnwrap(store.latestHandoff(threadId: "thread-atlas-root"))
        XCTAssertEqual(handoff.reason, .quota)
        XCTAssertEqual(handoff.cacheImpact, .cold)
        XCTAssertEqual(handoff.contextPolicy, .compact)
        XCTAssertEqual(handoff.pinGeneration, 12)
        XCTAssertEqual(handoff.summaryStats?.turnsCompacted, 2)
        XCTAssertEqual(handoff.fromRoute.harnessKey, "codex")
        XCTAssertEqual(handoff.toRoute.harnessKey, "claude")

        // Route switch, restart, and failback actions via AkortBridge
        let target = RouteTargetRecord(
            environmentId: "env-studio",
            harnessKey: "claude",
            modelKey: "Claude Opus",
            poolKey: "Team",
            effortKey: "high",
            executionMode: .localExecution
        )
        await store.switchAgentRoute(
            agentId: "node-map",
            target: target,
            applyTiming: .nextTurn,
            contextPolicy: .compact
        )
        await store.restartAgent(agentId: "node-map", contextPolicy: .keep)
        await store.failbackAgent(agentId: "node-map", pinGeneration: handoff.pinGeneration)
        XCTAssertNil(store.lastBridgeError)

        // Lane inspection & plan adoption
        let inspectedLane = await store.inspectLane(nodeId: "node-map")
        let inspection = try XCTUnwrap(inspectedLane)
        XCTAssertEqual(inspection.untriagedCount, 2)
        XCTAssertEqual(inspection.blockingOpenCount, 1)
        XCTAssertEqual(inspection.reviewRounds, 2)
        XCTAssertEqual(inspection.verdict, "Revise")
        XCTAssertEqual(inspection.adoption?.adoptedAtSha, "3ab82c11")

        await store.adoptAgent(nodeId: "node-location", agentId: "node-location")
        XCTAssertTrue(store.planAdoptions.contains { $0.nodeId == "node-location" })

        // Thread read grants create + revoke
        let initialGrantCount = store.threadReadGrants.count
        await store.createThreadReadGrant(
            threadId: "thread-atlas-root",
            granteeId: "node-location",
            granteeKind: .agent
        )
        XCTAssertEqual(store.threadReadGrants.count, initialGrantCount + 1)
        let createdGrant = try XCTUnwrap(store.threadReadGrants.last)
        await store.revokeThreadReadGrant(grantId: createdGrant.id)
        let revokedGrant = try XCTUnwrap(store.threadReadGrants.first { $0.id == createdGrant.id })
        XCTAssertNotNil(revokedGrant.revokedAtMs)
    }

    private static func makePngHeaderData(width: UInt32, height: UInt32) -> Data {
        var bytes: [UInt8] = [
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, // PNG signature
            0x00, 0x00, 0x00, 0x0D,                         // IHDR length (13)
            0x49, 0x48, 0x44, 0x52                          // "IHDR"
        ]
        bytes.append(UInt8((width >> 24) & 0xFF))
        bytes.append(UInt8((width >> 16) & 0xFF))
        bytes.append(UInt8((width >> 8) & 0xFF))
        bytes.append(UInt8(width & 0xFF))
        bytes.append(UInt8((height >> 24) & 0xFF))
        bytes.append(UInt8((height >> 16) & 0xFF))
        bytes.append(UInt8((height >> 8) & 0xFF))
        bytes.append(UInt8(height & 0xFF))
        bytes.append(contentsOf: [0x08, 0x02, 0x00, 0x00, 0x00]) // 8-bit RGB
        return Data(bytes)
    }
}
