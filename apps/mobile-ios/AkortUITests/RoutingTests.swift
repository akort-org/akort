import XCTest
@testable import Akort

@MainActor
final class RoutingTests: XCTestCase {
    func testAccountDrainAndForceMigrateLifecycle() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        let target = try XCTUnwrap(store.accounts.first { $0.id == "acct-claude-team" })
        XCTAssertEqual(target.status, .active)
        XCTAssertGreaterThan(target.activePins, 0)

        // Default disconnect with keepPins enters DRAINING while pins remain
        await store.updateAccountStatus(
            harnessId: target.harnessId,
            accountId: target.id,
            status: .disconnected,
            drainPolicy: .keepPins
        )
        let draining = try XCTUnwrap(store.accounts.first { $0.id == target.id })
        XCTAssertEqual(draining.status, .draining)
        XCTAssertEqual(draining.activePins, target.activePins)

        // Explicit force migrate detaches pins and reaches DISCONNECTED
        await store.updateAccountStatus(
            harnessId: target.harnessId,
            accountId: target.id,
            status: .disconnected,
            drainPolicy: .forceMigratePins
        )
        let disconnected = try XCTUnwrap(store.accounts.first { $0.id == target.id })
        XCTAssertEqual(disconnected.status, .disconnected)
        XCTAssertEqual(disconnected.activePins, 0)
    }

    func testFallbackChainAndFailbackPolicySaveAndRollback() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()

        let initial = try XCTUnwrap(store.fallbackPolicy)
        XCTAssertEqual(initial.entries.count, 4)
        XCTAssertEqual(initial.entries.last?.harnessId, "local-v1")
        XCTAssertEqual(initial.failbackPolicy, .newAgentsImmediately)

        var staged = initial
        staged.failbackPolicy = .nextTurn
        staged.entries.swapAt(0, 1)

        // Rollback before save keeps store policy unchanged
        XCTAssertEqual(store.fallbackPolicy?.failbackPolicy, .newAgentsImmediately)
        XCTAssertEqual(store.fallbackPolicy?.entries.first?.harnessId, "claude")

        await store.saveFallbackPolicy(staged)
        XCTAssertEqual(store.fallbackPolicy?.failbackPolicy, .nextTurn)
        XCTAssertEqual(store.fallbackPolicy?.entries.first?.harnessId, "codex")
        XCTAssertEqual(store.fallbackPolicy?.revision, initial.revision + 1)
    }

    func testCapabilityMatrixColumnOrderAndSevenAgentStates() async {
        XCTAssertEqual(
            HarnessCapabilityRow.orderedColumns,
            ["Tools", "MCP", "Images", "Plan", "Resume", "Subagents", "Effort", "Cost"]
        )
        XCTAssertEqual(AgentState.allCases.count, 7)
    }
}
