import XCTest
@testable import Akort

@MainActor
final class DraftStoreTests: XCTestCase {
    private let studio = DraftSlot(environmentId: "env-studio", key: "thread-1")
    private let north = DraftSlot(environmentId: "env-north", key: "thread-1")

    func testTwoHostsWithTheSameThreadIdKeepTheirOwnText() throws {
        var drafts = Drafts()
        drafts.write(studio, "studio text")
        drafts.write(north, "north text")

        let taken = try XCTUnwrap(drafts.claim([drafts[studio].token]))
        XCTAssertEqual(taken.map(\.text), ["studio text"])
        XCTAssertEqual(drafts[studio].text, "")
        XCTAssertEqual(drafts[north].text, "north text")
        XCTAssertNil(drafts.claim(taken.map(\.token)), "a spent token takes nothing")

        drafts.write(studio, "typed since")
        drafts.restore(taken)
        XCTAssertEqual(drafts[studio].text, "studio text\ntyped since")
        XCTAssertEqual(drafts[north].text, "north text")
    }

    func testAClaimTakesAllOfItsDraftsOrNone() {
        let grantee = DraftSlot(environmentId: "env-studio", key: DraftKeys.grantGrantee)
        var drafts = Drafts()
        drafts.write(studio, "thread")
        drafts.write(grantee, "old")
        let tokens = [drafts[studio].token, drafts[grantee].token]
        drafts.write(grantee, "new")

        XCTAssertNil(drafts.claim(tokens))
        XCTAssertEqual(drafts[studio].text, "thread")
        XCTAssertEqual(drafts[grantee].text, "new")
    }

    func testTextTypedBeforeAnyHostGoesToTheFirstHostOnly() {
        let unaddressed = DraftSlot(environmentId: "", key: "thread-1")
        var drafts = Drafts()
        drafts.write(unaddressed, "early")
        drafts.adoptFirstHost("env-studio")
        drafts.adoptFirstHost("env-north")
        XCTAssertEqual(drafts[studio].text, "early")

        drafts.write(unaddressed, "early, late")
        XCTAssertEqual(drafts[studio].text, "early, late")
        XCTAssertEqual(drafts[north].text, "")
    }

    func testTheHostPickerOfTheMissionFormNeverMovesItsText() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        let threadId = try XCTUnwrap(store.missions.first?.rootThreadId)
        let studioPrompt = store.type("For the studio", into: DraftKeys.newMissionPrompt)

        await store.selectHost(envId: "env-north")
        XCTAssertEqual(store.composerDraft(DraftKeys.newMissionPrompt).text, "")
        XCTAssertNil(store.claimDraft(studioPrompt.token, threadId: threadId))
        XCTAssertNotNil(store.lastBridgeError)
        store.draftBinding(studioPrompt.token).wrappedValue = "For the studio, late"
        XCTAssertEqual(store.composerDraft(DraftKeys.newMissionPrompt).text, "")
        XCTAssertTrue(store.pendingOutbox.isEmpty)

        await store.selectHost(envId: "env-studio")
        XCTAssertEqual(store.composerDraft(DraftKeys.newMissionPrompt).text, "For the studio, late")
    }

    func testARefusedSubmitGivesEveryTextBackToTheHostItWasWrittenFor() async {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        let node = store.type("node-1", into: DraftKeys.adoptNode)
        let agent = store.type("agent-1", into: DraftKeys.adoptAgent)

        let adoption = store.submitDrafts([node.token, agent.token]) { texts in
            XCTAssertEqual(texts, ["node-1", "agent-1"])
            await store.selectHost(envId: "env-north")
            return false
        }
        XCTAssertEqual(store.composerDraft(DraftKeys.adoptNode).text, "")
        let isAccepted = await adoption.value

        XCTAssertFalse(isAccepted)
        XCTAssertNotNil(store.lastBridgeError)
        XCTAssertEqual(store.composerEnvironmentId, "env-north")
        XCTAssertEqual(store.composerDraft(DraftKeys.adoptNode).text, "")
        XCTAssertEqual(store.drafts[node.token.slot].text, "node-1")
        XCTAssertEqual(store.drafts[agent.token.slot].text, "agent-1")
    }

    func testAReplyClearsOnlyItsOwnDraft() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        let requestId = try XCTUnwrap(store.needsYouItems.first { $0.desktopOutcome == nil }?.requestId)
        store.type("Later", into: DraftKeys.reply("req-other"))
        let reply = store.type("  My own words ", into: DraftKeys.reply(requestId))

        let isAccepted = await store.submitDrafts([reply.token]) { texts in
            XCTAssertEqual(texts, ["My own words"])
            return await store.submitNeedsYouAnswerAsync(requestId: requestId, answer: texts[0])
        }.value

        XCTAssertTrue(isAccepted)
        XCTAssertEqual(store.composerDraft(DraftKeys.reply(requestId)).text, "")
        XCTAssertEqual(store.composerDraft(DraftKeys.reply("req-other")).text, "Later")
    }

    func testAForgottenHostLosesItsDraftsAndNoOtherHostGetsThem() async throws {
        let store = AkortMobileStore(client: ShadowAkortMobileClient(mode: .shadow))
        await store.bootstrap()
        let host = store.composerEnvironmentId
        store.type("For the studio", into: "thread-1")

        await store.forgetHost(envId: host)
        XCTAssertEqual(store.composerDraft("thread-1").text, "")
        await store.selectHost(envId: "env-north")
        XCTAssertEqual(store.composerDraft("thread-1").text, "")
    }
}
