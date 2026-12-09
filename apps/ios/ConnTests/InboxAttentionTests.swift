import XCTest
@testable import Conn

final class InboxAttentionTests: XCTestCase {
    /// The roll-up reads every machine's session, so a machine that drops or reconnects must
    /// recompute it even when no shell publishes.
    @MainActor
    func testSessionChangeRecomputesAttentionWithoutAShellPublish() async {
        let publications = InboxPublications()
        let store = CoreStore(scope: "test-" + UUID().uuidString, deferOrbit: true, publications: publications)
        let committed = expectation(description: "attention recomputed")
        publications.onCommit = { committed.fulfill() }
        store.handleState(FfiSessionState(revision: 1, connectionId: 1, phase: .idle(message: nil),
                                          serverUrl: nil, environmentId: "b", offlineReady: false,
                                          showsOffline: false, hasConnected: true, identityEpoch: 1,
                                          failedTries: 0, startRetries: 0, inGrace: false))
        await fulfillment(of: [committed], timeout: 5)
    }

    /// An Orbit Instance connected on demand for a remote subagent stays out of `inboxOwners` so
    /// the thread list is never bloated, while remaining in `allOwners` for attention roll-up.
    @MainActor
    func testOnDemandInstanceIsExcludedFromInboxOwnersButIncludedInAllOwners() {
        let root = CoreStore(scope: "root-" + UUID().uuidString, deferOrbit: true)
        let hostNode = CoreStore(scope: "node-" + UUID().uuidString, deferOrbit: true)
        hostNode.isOrbitInstance = false
        let onDemandInstance = CoreStore(scope: "inst-" + UUID().uuidString, deferOrbit: true)
        onDemandInstance.isOrbitInstance = true

        root.registerLinked(hostNode)
        root.registerLinked(onDemandInstance)

        XCTAssertFalse(hostNode.isUnlistedInstance)
        XCTAssertTrue(onDemandInstance.isUnlistedInstance)
        XCTAssertEqual(root.inboxOwners.map(\.scope), [root.scope, hostNode.scope])
        XCTAssertEqual(root.allOwners.map(\.scope), [root.scope, hostNode.scope, onDemandInstance.scope])
    }
}
