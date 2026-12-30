import XCTest
@testable import Akort

@MainActor
final class CommandCenterTests: XCTestCase {
    func testMissionsAndThreadDraftSurviveSwitch() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        XCTAssertEqual(store.missions.map(\.project), ["Atlas", "Beacon", "Cedar"])
        let threadId = try XCTUnwrap(store.missions.first?.rootThreadId)
        store.updateDraft(store.composerDraft(threadId: threadId).token, text: "Keep 2s refresh on LAN")

        XCTAssertEqual(store.draftsByThread[threadId], "Keep 2s refresh on LAN")
        XCTAssertGreaterThanOrEqual(AkortMetrics.minHitTarget, 44)
        XCTAssertEqual(AkortMetrics.topBarHeight, 88)
        XCTAssertEqual(AkortMetrics.tabBarHeight, 83)
    }

    func testDepthFourTreeClampingAndNeedsYouDesktopConflict() async {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        XCTAssertEqual(AkortMetrics.treeMaxVisibleDepth, 4)
        XCTAssertEqual(AkortMetrics.treeIndentPerLevel, 16)
        XCTAssertTrue(store.treeNodes.contains { $0.depth > AkortMetrics.treeMaxVisibleDepth })

        let desktopWon = store.needsYouItems.first { $0.desktopOutcome != nil }
        XCTAssertNotNil(desktopWon)
        if let req = desktopWon {
            store.submitNeedsYouAnswer(requestId: req.requestId, answer: "Local override")
            XCTAssertTrue(store.needsYouItems.contains { $0.requestId == req.requestId })
        }
    }

    func testRecoveryBannerStaysClearedWhenDelayedAttemptHasPositiveRemaining() async {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        XCTAssertEqual(store.confirmedRecoveryBannerCount, 3)

        // Confirmed batch reaches zero at a higher revision
        store.applyConfirmedRecoveryBatch(
            RecoveryBatch(
                recoveryId: "rec-atlas-01",
                revision: 5,
                createdAtMs: 1_734_100_001_000,
                totalLeads: 3,
                unresolvedCount: 0
            )
        )
        XCTAssertEqual(store.confirmedRecoveryBannerCount, 0)

        // Delayed attempt page arrives with positive remainingUnresolved and must not revive banner
        store.mergeRecoveryAttemptResponse(
            ResumeAllResponse(
                recoveryId: "rec-atlas-01",
                outcomes: [
                    RecoveryLeadOutcome(leadId: "lead-02", status: .failedRetryable, errorClass: "TIMEOUT", detail: "Retryable")
                ],
                pageInfo: PageInfo(nextPageToken: nil, hasMore: false),
                remainingUnresolved: 2
            )
        )
        XCTAssertEqual(store.confirmedRecoveryBannerCount, 0)
    }

    func testOfflineQueueDoesNotMutateServerTranscriptUntilReconciled() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        let threadId = try XCTUnwrap(store.missions.first?.rootThreadId)
        let beforeCount = store.messagesByThread[threadId]?.count ?? 0

        store.isEnvironmentDisconnected = true
        await store.queueMessageAsync(threadId: threadId, text: "Run offline check when back")

        XCTAssertEqual(store.messagesByThread[threadId]?.count, beforeCount)
        XCTAssertEqual(store.pendingOutbox.count, 1)
    }
}
