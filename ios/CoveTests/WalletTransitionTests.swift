@testable import Cove
import CoveCore
import os
import XCTest

final class WalletTransitionTests: XCTestCase {
    private struct WalletLoadStartTimeout: Error {}
    @MainActor
    func testWalletSwitchPreservesQueuedAndLateWarningsInOrder() async throws {
        let first = WalletManager(preview: .only)
        var otherMetadata = first.walletMetadata
        otherMetadata.id = UUID().uuidString
        let other = WalletManager(preview: .only, otherMetadata)
        let reopened = WalletManager(preview: .only, first.walletMetadata)
        var loads = [first, other, reopened]
        let cache = ManagerCache(
            backgroundScanTaskHandler: BackgroundScanTaskHandler(),
            loadWalletManager: { _, _ in loads.removeFirst() }
        )
        let delegate = TestWalletManagerDelegate()
        let origin = UUID()
        _ = try await cache.ensureWalletManagerLoaded(id: first.id, delegate: delegate)
        first.apply(.sendFlowError(.payjoinInputsSpent))
        let queued = try XCTUnwrap(first.sendFlowErrorAlert)

        _ = try await cache.ensureWalletManagerLoaded(id: other.id, delegate: delegate)
        XCTAssertFalse(first.canApplyReconcileMessages)
        first.reportPaymentFailure(.earlierPaymentRecorded, from: origin)
        XCTAssertNil(other.sendFlowErrorAlert)

        reopened.apply(.sendFlowError(.payjoinUnresolved))
        _ = try await cache.ensureWalletManagerLoaded(id: first.id, delegate: delegate)
        first.acknowledgePaymentFailure(queued.id)
        XCTAssertEqual(reopened.sendFlowErrorAlert?.id, queued.id)
        reopened.acknowledgePaymentFailure(queued.id)
        let late = try XCTUnwrap(reopened.sendFlowErrorAlert)
        XCTAssertEqual(late.item, .earlierPaymentRecorded)
        XCTAssertTrue(reopened.isEarlierPayment(on: UUID()))
        XCTAssertFalse(reopened.isEarlierPayment(on: origin))
        reopened.acknowledgePaymentFailure(late.id)
        XCTAssertEqual(reopened.sendFlowErrorAlert?.item, .wallet(.payjoinUnresolved))
    }

    @MainActor
    func testInvalidatedWalletCannotRestoreWarningsFromLateCallbacks() async throws {
        let first = WalletManager(preview: .only)
        let replacement = WalletManager(preview: .only, first.walletMetadata)
        let nextSession = WalletManager(preview: .only, first.walletMetadata)
        var loads = [first, replacement, nextSession]
        let cache = ManagerCache(
            backgroundScanTaskHandler: BackgroundScanTaskHandler(),
            loadWalletManager: { _, _ in loads.removeFirst() }
        )
        let delegate = TestWalletManagerDelegate()
        _ = try await cache.ensureWalletManagerLoaded(id: first.id, delegate: delegate)
        first.apply(.sendFlowError(.payjoinInputsSpent))
        XCTAssertNotNil(first.sendFlowErrorAlert)
        cache.clearWalletManager(id: first.id)
        _ = try await cache.ensureWalletManagerLoaded(id: first.id, delegate: delegate)
        first.reportPaymentFailure(.earlierPaymentRecorded, from: UUID())
        XCTAssertNil(replacement.sendFlowErrorAlert)

        replacement.apply(.sendFlowError(.payjoinUnresolved))
        XCTAssertNotNil(replacement.sendFlowErrorAlert)
        cache.clearPaymentWarnings()
        cache.clearWalletManager()
        _ = try await cache.ensureWalletManagerLoaded(id: first.id, delegate: delegate)
        replacement.reportPaymentFailure(.earlierPaymentRecorded, from: UUID())
        XCTAssertNil(nextSession.sendFlowErrorAlert)
        nextSession.apply(.sendFlowError(.payjoinInputsSpent))
        XCTAssertEqual(nextSession.sendFlowErrorAlert?.item, .wallet(.payjoinInputsSpent))
    }

    @MainActor
    func testDirectFailureKeepsItsConfirmationIdentity() throws {
        let manager = WalletManager(preview: .only)
        let origin = UUID()
        manager.reportPaymentFailure(.wallet(.signAndBroadcast), from: origin)
        manager.apply(.sendFlowError(.recoveryStateNotSaved))

        let first = try XCTUnwrap(manager.sendFlowErrorAlert)
        XCTAssertFalse(manager.isEarlierPayment(on: origin))
        XCTAssertTrue(manager.isEarlierPayment(on: UUID()))
        XCTAssertTrue(manager.isEarlierPayment(on: nil))
        XCTAssertEqual(first.item.localizedMessage, "Unable to broadcast this transaction. Please try again.")
        XCTAssertEqual(first.item.earlierMessage, "Unable to broadcast an earlier payment. Check your transaction history.")

        manager.acknowledgePaymentFailure(first.id)
        XCTAssertFalse(manager.isEarlierPayment(on: origin))
        XCTAssertEqual(manager.sendFlowErrorAlert?.item, .wallet(.recoveryStateNotSaved))
    }

    func testEarlierWarningCannotReleaseANewerSend() {
        var progress = SendState.sending
        let earlier = TaggedItem(PaymentFailure.wallet(.signAndBroadcast))
        progress.paymentWarningChanged(earlier)
        XCTAssertEqual(progress, .sending)
        progress.paymentWarningChanged(nil)
        XCTAssertEqual(progress, .sending)

        progress = .error("current failure")
        progress.paymentWarningChanged(earlier)
        XCTAssertEqual(progress, .error("current failure"))
        progress.paymentWarningChanged(nil)
        XCTAssertEqual(progress, .idle)
    }

    @MainActor
    func testSettlingEndsOnlyForTheMatchingPayment() throws {
        let manager = WalletManager(preview: .only)
        manager.apply(.payjoinStatusChanged(.noPendingRecord))
        XCTAssertNil(manager.endedPayjoin)

        manager.apply(.payjoinStatusChanged(.settling(sessionId: "A")))
        manager.apply(.payjoinStatusChanged(.recoveryRequired(sessionId: "B")))
        XCTAssertNil(manager.endedPayjoin)

        manager.apply(.payjoinStatusChanged(.settling(sessionId: "A")))
        manager.apply(.payjoinStatusChanged(.noPendingRecord))
        let ended = try XCTUnwrap(manager.endedPayjoin)
        XCTAssertEqual(ended.item, "A")

        var progress = SendState.sending
        progress.endPayjoinIfNeeded(session: "A", ended: ended, previousEndID: nil, current: manager.payjoinStatus)
        XCTAssertEqual(progress, .idle)
    }

    @MainActor
    func testOnlyAnActiveMatchingPayjoinCanEndOnEmptyStore() throws {
        let manager = WalletManager(preview: .only)
        let active = PayjoinStatus.negotiating(sessionId: "A", expiresAtSecs: 100)
        manager.apply(.payjoinStatusChanged(active))
        manager.apply(.payjoinStatusChanged(.noPendingRecord))
        manager.apply(.sendFlowError(.recoveryStateNotSaved))

        let ended = try XCTUnwrap(manager.endedPayjoin)
        XCTAssertEqual(ended.item, "A")
        XCTAssertEqual(manager.sendFlowErrorAlert?.item, .wallet(.recoveryStateNotSaved))

        var progress = SendState.sending
        progress.endPayjoinIfNeeded(session: nil, ended: ended, previousEndID: nil, current: .noPendingRecord)
        XCTAssertEqual(progress, .sending)
        progress.endPayjoinIfNeeded(session: "B", ended: ended, previousEndID: nil, current: .noPendingRecord)
        XCTAssertEqual(progress, .sending)
        progress.endPayjoinIfNeeded(session: "A", ended: ended, previousEndID: ended.id, current: .noPendingRecord)
        XCTAssertEqual(progress, .sending)
        progress.endPayjoinIfNeeded(session: "A", ended: ended, previousEndID: nil, current: active)
        XCTAssertEqual(progress, .sending)
        progress.endPayjoinIfNeeded(session: "A", ended: ended, previousEndID: nil, current: manager.payjoinStatus)
        XCTAssertEqual(progress, .idle)
    }

    @MainActor
    func testCompletedPaymentAndRepeatedEmptyReadsDoNotEndAnotherAttempt() throws {
        let manager = WalletManager(preview: .only)
        let txid = confirmDetailsPreviewNew().id()
        manager.apply(.payjoinStatusChanged(.broadcasting(sessionId: "A", txid: txid, kind: .proposal)))
        manager.apply(.payjoinStatusChanged(.completed(sessionId: "A", txid: txid, kind: .proposal, feePaid: nil)))
        manager.apply(.payjoinStatusChanged(.noPendingRecord))
        XCTAssertNil(manager.endedPayjoin)

        manager.apply(.payjoinStatusChanged(.broadcasting(sessionId: "B", txid: txid, kind: .fallback)))
        manager.apply(.payjoinStatusChanged(.noPendingRecord))
        let ended = try XCTUnwrap(manager.endedPayjoin)
        XCTAssertEqual(ended.item, "B")

        manager.apply(.payjoinStatusChanged(.noPendingRecord))
        XCTAssertEqual(manager.endedPayjoin?.id, ended.id)
    }

    @MainActor
    func testPaymentWarningsSurviveCoverAndStaleDismissal() throws {
        let manager = WalletManager(preview: .only)
        manager.reportPaymentFailure(PaymentFailure(WalletManagerError.PayjoinRecorded), from: UUID())
        let first = try XCTUnwrap(manager.sendFlowErrorAlert)
        XCTAssertEqual(first.item, .earlierPaymentRecorded)

        var visible: UUID?
        let firstBinding = manager.paymentFailureBinding { visible }
        manager.apply(.sendFlowError(.payjoinInputsSpent))
        XCTAssertNil(firstBinding.wrappedValue)
        firstBinding.wrappedValue = nil
        XCTAssertEqual(manager.sendFlowErrorAlert?.id, first.id)

        visible = first.id
        XCTAssertEqual(firstBinding.wrappedValue?.id, first.id)
        firstBinding.wrappedValue = nil

        let second = try XCTUnwrap(manager.sendFlowErrorAlert)
        XCTAssertEqual(second.item, .wallet(.payjoinInputsSpent))
        XCTAssertNotEqual(first.id, second.id)
        visible = second.id
        firstBinding.wrappedValue = nil
        XCTAssertEqual(manager.sendFlowErrorAlert?.id, second.id)

        let next = manager.paymentFailureBinding { visible }
        XCTAssertEqual(next.wrappedValue?.id, second.id)
        next.wrappedValue = nil
        XCTAssertNil(manager.sendFlowErrorAlert)
    }

    @MainActor
    func testCancellationFailureDoesNotReportABroadcastFailure() {
        let context = SendFlowErrorAlertContext(alertState: .constant(nil))
        let cancellation = PaymentFailure.wallet(.payjoinCancellationNotSaved)
        let broadcast = PaymentFailure.wallet(.signAndBroadcast)

        XCTAssertEqual(cancellation.alert(context: context).title, "Error!")
        XCTAssertEqual(broadcast.alert(context: context).title, "Error Broadcasting!")
    }
}

extension WalletTransitionTests {
    @MainActor
    private func makeSendFlowManager() throws -> (WalletManager, SendFlowManager) {
        let walletManager = WalletManager(preview: .only)
        let presenter = SendFlowPresenter(
            routing: TestSendFlowRouting(),
            manager: walletManager
        )
        let sendFlowManager = SendFlowManager(
            TestSendFlowRustManager(walletId: walletManager.id),
            presenter: presenter
        )

        return (walletManager, sendFlowManager)
    }

    private func makeSendFlowManagerCache() -> ManagerCache {
        ManagerCache(
            backgroundScanTaskHandler: BackgroundScanTaskHandler(),
            makeSendFlowManager: { walletManager, presenter in
                SendFlowManager(
                    TestSendFlowRustManager(walletId: walletManager.id),
                    presenter: presenter
                )
            }
        )
    }

    private func router(sendingFrom ids: WalletId...) -> Router {
        var router = AppManager.shared.router
        router.routes = ids.map { .send(.setAmount(id: $0, request: nil)) }
        return router
    }

    private func drainMainQueue() async {
        await withCheckedContinuation { continuation in
            DispatchQueue.main.async {
                continuation.resume()
            }
        }
    }

    @MainActor
    private func waitUntilWalletLoadStarts(
        _ loadStarted: @escaping () -> Bool,
        onTimeout: () -> Void
    ) async throws {
        let startedAt = Date()
        while !loadStarted() {
            if Date().timeIntervalSince(startedAt) >= 5 {
                onTimeout()
                throw WalletLoadStartTimeout()
            }

            await drainMainQueue()
        }
    }

    func testRecoveryPrioritizesCachedWalletThenDisplayOrder() {
        var plan = WalletTransitionRecoveryPlan()
        plan.recordAttempt("wallet-b")

        XCTAssertEqual(
            plan.candidates(
                cachedWalletId: "wallet-a",
                displayedIds: ["wallet-c", "wallet-a", "wallet-b", "wallet-d"]
            ),
            ["wallet-a", "wallet-c", "wallet-d"]
        )
    }

    func testCacheRaceUsesMatchingWinnerEvenAfterInvalidation() {
        var state = WalletManagerCacheState()
        let token = state.loadToken(for: "wallet-b")
        state.invalidate(.wallet("wallet-b"))
        state.invalidate(.all)

        XCTAssertEqual(
            WalletManagerCacheLoadDecision.resolve(
                token: token,
                currentState: state,
                cachedWalletId: "wallet-b"
            ),
            .useCached
        )
    }

    func testCacheRaceRejectsSupersedingReplacement() {
        var state = WalletManagerCacheState()
        let token = state.loadToken(for: "wallet-b")
        state.managerChanged()

        XCTAssertEqual(
            WalletManagerCacheLoadDecision.resolve(
                token: token,
                currentState: state,
                cachedWalletId: "wallet-c"
            ),
            .cancelLoaded
        )
    }

    func testCacheRaceInstallsOverUnchangedDifferentWallet() {
        let state = WalletManagerCacheState()
        let token = state.loadToken(for: "wallet-b")

        XCTAssertEqual(
            WalletManagerCacheLoadDecision.resolve(
                token: token,
                currentState: state,
                cachedWalletId: "wallet-a"
            ),
            .installLoaded
        )
    }

    func testCacheRaceInstallsTargetAfterUnrelatedClear() {
        var state = WalletManagerCacheState()
        let token = state.loadToken(for: "wallet-b")
        state.invalidate(.wallet("wallet-a"))

        XCTAssertEqual(
            WalletManagerCacheLoadDecision.resolve(
                token: token,
                currentState: state,
                cachedWalletId: nil
            ),
            .installLoaded
        )
    }

    func testCacheRaceCancelsTargetAfterTargetedClearWithoutCachedManager() {
        var state = WalletManagerCacheState()
        let token = state.loadToken(for: "wallet-b")
        state.invalidate(.wallet("wallet-b"))

        XCTAssertEqual(
            WalletManagerCacheLoadDecision.resolve(
                token: token,
                currentState: state,
                cachedWalletId: nil
            ),
            .cancelLoaded
        )
    }

    func testCacheRaceCancelsTargetAfterClearAllWithoutCachedManager() {
        var state = WalletManagerCacheState()
        let token = state.loadToken(for: "wallet-b")
        state.invalidate(.all)

        XCTAssertEqual(
            WalletManagerCacheLoadDecision.resolve(
                token: token,
                currentState: state,
                cachedWalletId: nil
            ),
            .cancelLoaded
        )
    }

    func testCacheRaceRejectsPublicationWhenAllWaitersAreStale() {
        let state = WalletManagerCacheState()
        let token = state.loadToken(for: "wallet-b")

        XCTAssertEqual(
            WalletManagerCacheLoadDecision.resolve(
                token: token,
                currentState: state,
                cachedWalletId: nil,
                hasCurrentWaiter: false
            ),
            .cancelLoaded
        )
    }

    @MainActor
    func testConcurrentWalletLoadsShareThePublishedManager() async throws {
        let expectedManager = WalletManager(preview: .only)
        var resumeLoad: CheckedContinuation<Void, Never>?
        var loadCount = 0
        let cache = ManagerCache(
            backgroundScanTaskHandler: BackgroundScanTaskHandler(),
            loadWalletManager: { _, _ in
                loadCount += 1
                await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                    resumeLoad = continuation
                }

                return expectedManager
            }
        )
        let delegate = TestWalletManagerDelegate()

        let firstLoad = Task { @MainActor in
            try await cache.ensureWalletManagerLoaded(id: expectedManager.id, delegate: delegate)
        }
        try await waitUntilWalletLoadStarts({ loadCount > 0 }) {
            firstLoad.cancel()
            resumeLoad?.resume()
            resumeLoad = nil
        }

        let secondLoad = Task { @MainActor in
            try await cache.ensureWalletManagerLoaded(id: expectedManager.id, delegate: delegate)
        }
        await drainMainQueue()
        XCTAssertEqual(loadCount, 1)

        resumeLoad?.resume()
        let firstManager = try await firstLoad.value
        let secondManager = try await secondLoad.value

        XCTAssertTrue(firstManager === expectedManager)
        XCTAssertTrue(secondManager === expectedManager)
        XCTAssertTrue(cache.cachedWalletManager(id: expectedManager.id) === expectedManager)

        cache.clearWalletManager()
    }

    @MainActor
    func testStaleWalletLoadClosesWithoutPublishing() async throws {
        var isCurrent = true

        try await assertInFlightLoadIsCancelled(isCurrent: { isCurrent }) { _ in
            isCurrent = false
        }
    }

    @MainActor
    func testClearingWalletManagerInvalidatesInFlightLoad() async throws {
        try await assertInFlightLoadIsCancelled { cache in
            cache.clearWalletManager()
        }
    }

    /// Starts a suspended wallet load, runs `invalidate` while it is in flight, then expects the
    /// load to be cancelled without publishing the manager
    @MainActor
    private func assertInFlightLoadIsCancelled(
        isCurrent: @escaping @MainActor () -> Bool = { true },
        invalidate: (ManagerCache) -> Void
    ) async throws {
        let expectedManager = WalletManager(preview: .only)
        var loadStarted = false
        var resumeLoad: CheckedContinuation<Void, Never>?
        let cache = ManagerCache(
            backgroundScanTaskHandler: BackgroundScanTaskHandler(),
            loadWalletManager: { _, _ in
                loadStarted = true
                await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                    resumeLoad = continuation
                }

                return expectedManager
            }
        )
        let delegate = TestWalletManagerDelegate()

        let load = Task { @MainActor in
            try await cache.ensureWalletManagerLoaded(
                id: expectedManager.id,
                delegate: delegate,
                isCurrent: isCurrent
            )
        }
        try await waitUntilWalletLoadStarts({ loadStarted }) {
            load.cancel()
            resumeLoad?.resume()
            resumeLoad = nil
        }

        invalidate(cache)
        resumeLoad?.resume()

        do {
            _ = try await load.value
            XCTFail("invalidated wallet load must be cancelled")
        } catch is CancellationError {}

        XCTAssertNil(cache.cachedWalletManager(id: expectedManager.id))
        XCTAssertFalse(expectedManager.canApplyReconcileMessages)
    }

    @MainActor
    func testCurrentWalletLoadReceivesWinnerWhenAnotherWaiterIsStale() async throws {
        let expectedManager = WalletManager(preview: .only)
        var resumeLoad: CheckedContinuation<Void, Never>?
        var staleIsCurrent = true
        var loadCount = 0
        let cache = ManagerCache(
            backgroundScanTaskHandler: BackgroundScanTaskHandler(),
            loadWalletManager: { _, _ in
                loadCount += 1
                await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
                    resumeLoad = continuation
                }

                return expectedManager
            }
        )
        let delegate = TestWalletManagerDelegate()

        let staleLoad = Task { @MainActor in
            try await cache.ensureWalletManagerLoaded(
                id: expectedManager.id,
                delegate: delegate,
                isCurrent: { staleIsCurrent }
            )
        }
        try await waitUntilWalletLoadStarts({ loadCount > 0 }) {
            staleLoad.cancel()
            resumeLoad?.resume()
            resumeLoad = nil
        }

        let currentLoad = Task { @MainActor in
            try await cache.ensureWalletManagerLoaded(id: expectedManager.id, delegate: delegate)
        }
        await drainMainQueue()
        XCTAssertEqual(loadCount, 1)

        staleIsCurrent = false
        resumeLoad?.resume()

        do {
            _ = try await staleLoad.value
            XCTFail("stale wallet waiter must be cancelled")
        } catch is CancellationError {}

        let winner = try await currentLoad.value
        XCTAssertTrue(winner === expectedManager)
        XCTAssertTrue(cache.cachedWalletManager(id: expectedManager.id) === expectedManager)
        XCTAssertTrue(expectedManager.canApplyReconcileMessages)

        cache.clearWalletManager()
    }

    @MainActor
    func testClearingWalletManagerAlsoClearsCoinControlManager() async throws {
        let walletManager = WalletManager(preview: .only)
        let coinControlManager = CoinControlManager(
            RustCoinControlManager.previewNew(outputCount: 1, changeCount: 0)
        )
        let cache = ManagerCache(
            backgroundScanTaskHandler: BackgroundScanTaskHandler(),
            loadWalletManager: { _, _ in walletManager }
        )

        _ = try await cache.ensureWalletManagerLoaded(id: walletManager.id, delegate: TestWalletManagerDelegate())
        cache.setCoinControlManager(coinControlManager)

        cache.clearWalletManager()

        XCTAssertNil(cache.cachedWalletManager(id: walletManager.id))
        XCTAssertFalse(walletManager.canApplyReconcileMessages)
        XCTAssertNil(cache.coinControlManager)
        XCTAssertFalse(coinControlManager.canApplyReconcileMessages)
    }

    func testRepeatedInvalidationAdvancesWhenCacheIsEmpty() {
        var state = WalletManagerCacheState()
        state.invalidate(.wallet("wallet-b"))
        let targetedToken = state.loadToken(for: "wallet-b")
        state.invalidate(.wallet("wallet-b"))

        XCTAssertTrue(state.invalidated(targetedToken))

        state.invalidate(.all)
        let allToken = state.loadToken(for: "wallet-c")
        state.invalidate(.all)

        XCTAssertTrue(state.invalidated(allToken))
    }

    func testClosingFailureRetriesOnlyTheRequestedWallet() {
        let error = WalletManagerError.WalletLifecycle(
            .managerClosing(walletId: "wallet-a")
        )

        XCTAssertTrue(walletManagerIsClosing(error, walletId: "wallet-a"))
        XCTAssertFalse(walletManagerIsClosing(error, walletId: "wallet-b"))
    }

    func testConstructionInProgressRetriesOnlyTheRequestedWallet() {
        let error = WalletManagerError.WalletLifecycle(
            .constructionInProgress(walletId: "wallet-a")
        )

        XCTAssertTrue(walletManagerConstructionIsInProgress(error, walletId: "wallet-a"))
        XCTAssertFalse(walletManagerConstructionIsInProgress(error, walletId: "wallet-b"))
        XCTAssertFalse(walletManagerIsClosing(error, walletId: "wallet-a"))
    }

    func testCommittedAddressSwitchRecoveryIsNotAPreCommitFailure() {
        let committed = WalletManagerError.AddressTypeSwitchCommittedWithRecoveryPending(
            addressType: .legacy,
            failures: []
        )

        XCTAssertEqual(
            committedAddressTypeSwitchResult(committed, requestedType: .legacy),
            .committedWithRecoveryPending
        )
        XCTAssertNil(
            committedAddressTypeSwitchResult(committed, requestedType: .wrappedSegwit)
        )
        XCTAssertNil(
            committedAddressTypeSwitchResult(
                WalletManagerError.UnableToSwitch(.legacy, "not committed"),
                requestedType: .legacy
            )
        )
    }

    func testRetainedWalletManagerRejectsRustAccessAfterClose() async {
        let manager = WalletManager(preview: .only)
        manager.close()

        XCTAssertFalse(manager.canApplyReconcileMessages)
        XCTAssertFalse(manager.hasRecoveryWords())

        do {
            try await manager.validateMetadata()
            XCTFail("closed manager must reject later Rust access")
        } catch {
            XCTAssertEqual(error.localizedDescription, "Wallet manager is closed")
        }

        manager.close()
        XCTAssertFalse(manager.canApplyReconcileMessages)
    }

    @MainActor
    func testRetainedSendFlowManagerRejectsWorkAndReconciliationAfterClose() async throws {
        let (walletManager, manager) = try makeSendFlowManager()
        defer { walletManager.close() }

        manager.enteringBtcAmount = "before-close"
        manager.debouncedDispatch(.refreshWalletBalance, for: .seconds(10))
        manager.presenter.alertState = .init(.general(title: "Old", message: "Old"))
        manager.apply(
            .setAlert(.general(title: "Queued", message: "Must not appear"))
        )

        manager.close()
        manager.close()

        XCTAssertFalse(manager.canApplyReconcileMessages)
        XCTAssertFalse(manager.validateAmount())
        XCTAssertFalse(manager.validateAddress())
        XCTAssertFalse(manager.amountExceedsBalance())
        XCTAssertNil(
            manager.sanitizeBtcEnteringAmount(oldValue: "1", newValue: "2")
        )
        XCTAssertNil(manager.utxos())
        let initializedAfterClose = await manager.waitForInit()
        XCTAssertFalse(initializedAfterClose)

        manager.dispatch(.refreshWalletBalance)
        manager.debouncedDispatch(.refreshWalletBalance, for: .milliseconds(1))
        manager.apply(.updateEnteringBtcAmount("stale-direct-update"))
        manager.reconcile(message: .updateEnteringBtcAmount("stale-update"))
        await drainMainQueue()
        try await Task.sleep(for: .milliseconds(700))

        XCTAssertEqual(manager.enteringBtcAmount, "before-close")
        XCTAssertNil(manager.presenter.alertState)

        do {
            _ = try await manager.getNewCustomFeeRateWithTotal(
                feeRate: FeeRate.fromSatPerVb(satPerVb: 1),
                feeSpeed: .slow
            )
            XCTFail("closed manager must reject later Rust access")
        } catch {
            XCTAssertEqual(error.localizedDescription, "Send flow manager is closed")
        }
    }

    @MainActor
    func testPreparingCoinControlDispatchesRouteUtxosBeforeReturning() async {
        let walletManager = WalletManager(preview: .only)
        defer { walletManager.close() }

        let rustManager = TestSendFlowRustManager(walletId: walletManager.id)
        let presenter = SendFlowPresenter(
            routing: TestSendFlowRouting(),
            manager: walletManager
        )
        let manager = SendFlowManager(rustManager, presenter: presenter)
        defer { manager.close() }

        let utxos = RustCoinControlManager.previewNew(outputCount: 2, changeCount: 0).utxos()
        await manager.prepareCoinControl(utxos: utxos)

        guard case let .setCoinControlMode(dispatchedUtxos)? = rustManager.actions.last else {
            XCTFail("expected coin-control route preparation")
            return
        }

        XCTAssertEqual(dispatchedUtxos, utxos)
    }

    @MainActor
    func testWalletCacheClearInvalidatesMatchingRetainedSendFlowManagers() throws {
        let (walletManager, retainedManager) = try makeSendFlowManager()
        defer { walletManager.close() }

        let cache = makeSendFlowManagerCache()
        let router = router(sendingFrom: walletManager.id)
        let cachedManager = try XCTUnwrap(cache.ensureSendFlowManager(
            walletManager,
            presenter: retainedManager.presenter,
            router: router,
            for: .setAmount(id: walletManager.id, request: nil)
        ))

        retainedManager.close()
        XCTAssertFalse(retainedManager.canApplyReconcileMessages)
        XCTAssertTrue(cache.cachedSendFlowManager(id: walletManager.id) === cachedManager)

        cache.clearWalletManager(id: "different-wallet")
        XCTAssertTrue(cachedManager.canApplyReconcileMessages)

        cache.clearWalletManager(id: walletManager.id)
        XCTAssertNil(cache.cachedSendFlowManager(id: walletManager.id))
        XCTAssertFalse(cachedManager.canApplyReconcileMessages)

        let replacement = try XCTUnwrap(cache.ensureSendFlowManager(
            walletManager,
            presenter: retainedManager.presenter,
            router: router,
            for: .setAmount(id: walletManager.id, request: nil)
        ))
        cache.clearWalletManager()

        XCTAssertNil(cache.cachedSendFlowManager(id: walletManager.id))
        XCTAssertFalse(replacement.canApplyReconcileMessages)
    }

    /// Coin control has no amount field, so when Rust moves the focus there while the first fee
    /// loads, the keyboard must close rather than stay with the address under an empty toolbar
    ///
    /// Confirm brings its own presenter, which the amount screen uses after Back, so it has to
    /// keep the kind of the send it continues
    @MainActor
    func testOnlyANormalSendFocusesTheAmount() throws {
        let walletManager = WalletManager(preview: .only)
        defer { walletManager.close() }

        let id = walletManager.id
        let confirm = SendRoute.hardwareExport(id: id, details: confirmDetailsPreviewNew())
        let cases: [(SendRoute, SendFlowPresenter.FocusField?)] = [
            (.setAmount(id: id, request: nil), .amount),
            (.coinControlSetAmount(id: id, utxos: []), nil),
        ]

        for (amountRoute, focusAfterAmountRequest) in cases {
            let cache = makeSendFlowManagerCache()
            defer { cache.clearSendFlowManager() }

            // reading AppManager.shared before startup ends stops the test host, and only the routes matter here
            let router = Router(
                app: FfiApp(noHandle: .init()),
                default: .settings(.main),
                routes: [.send(amountRoute), .send(confirm)]
            )

            for route in [amountRoute, confirm] {
                let presenter = SendFlowPresenter(routing: TestSendFlowRouting(), manager: walletManager)
                presenter.focusField = .amount

                let manager = try XCTUnwrap(cache.ensureSendFlowManager(
                    walletManager,
                    presenter: presenter,
                    router: router,
                    for: route
                ))
                XCTAssertEqual(presenter.focusField, focusAfterAmountRequest, "joining \(amountRoute.sessionKind() as Any)")

                manager.apply(.updateFocusField(.address))
                XCTAssertEqual(presenter.focusField, .address)

                manager.apply(.updateFocusField(.amount))
                XCTAssertEqual(presenter.focusField, focusAfterAmountRequest, "\(amountRoute.sessionKind() as Any)")
            }
        }
    }

    /// A send screen animating out after its route is gone must not leave a manager behind, since
    /// the next send screen reused it with the unit the wallet had when it was made
    @MainActor
    func testSendFlowManagerLivesOnlyWhileItsSendRouteIs() throws {
        let (walletManager, sendFlowManager) = try makeSendFlowManager()
        defer { walletManager.close() }
        defer { sendFlowManager.close() }

        let cache = makeSendFlowManagerCache()
        let presenter = sendFlowManager.presenter
        let normalSend = SendRoute.setAmount(id: walletManager.id, request: nil)

        let noSendRoute = router()
        XCTAssertNil(try cache.ensureSendFlowManager(
            walletManager,
            presenter: presenter,
            router: noSendRoute,
            for: normalSend
        ))
        XCTAssertNil(cache.cachedSendFlowManager(id: walletManager.id))

        let sending = router(sendingFrom: walletManager.id)
        let manager = try XCTUnwrap(cache.ensureSendFlowManager(
            walletManager,
            presenter: presenter,
            router: sending,
            for: normalSend
        ))

        cache.reconcileRouteOwnedManagers(router: sending)
        XCTAssertTrue(cache.cachedSendFlowManager(id: walletManager.id) === manager)
        XCTAssertTrue(manager.canApplyReconcileMessages)

        // a normal send opened over coin control's utxo list ends once the user is back at the
        // list, so the next send never inherits its amount and fee
        var coinControlList = router()
        coinControlList.routes = [.coinControl(.list(walletManager.id))]
        cache.reconcileRouteOwnedManagers(router: coinControlList)
        XCTAssertNil(cache.cachedSendFlowManager(id: walletManager.id))
        XCTAssertFalse(manager.canApplyReconcileMessages)

        // back from a coin control send to its utxo list keeps the recipient and fee
        let coinControlSend = SendRoute.coinControlSetAmount(id: walletManager.id, utxos: [])
        var continued = router()
        continued.routes = [.coinControl(.list(walletManager.id)), .send(coinControlSend)]
        let coinControlManager = try XCTUnwrap(cache.ensureSendFlowManager(
            walletManager,
            presenter: presenter,
            router: continued,
            for: coinControlSend
        ))

        cache.reconcileRouteOwnedManagers(router: coinControlList)
        XCTAssertTrue(cache.cachedSendFlowManager(id: walletManager.id) === coinControlManager)
        XCTAssertTrue(coinControlManager.canApplyReconcileMessages)

        // but a screen there can't start a send flow of its own
        cache.clearSendFlowManager()
        XCTAssertNil(try cache.ensureSendFlowManager(
            walletManager,
            presenter: presenter,
            router: coinControlList,
            for: normalSend
        ))

        let resumed = try XCTUnwrap(cache.ensureSendFlowManager(
            walletManager,
            presenter: presenter,
            router: sending,
            for: normalSend
        ))
        cache.reconcileRouteOwnedManagers(router: router(sendingFrom: "different-wallet"))
        XCTAssertNil(cache.cachedSendFlowManager(id: walletManager.id))
        XCTAssertFalse(resumed.canApplyReconcileMessages)
    }
}

@MainActor
extension WalletTransitionTests {
    /// A normal send opened while coin control's list keeps its draft, such as from a scanned
    /// payment link, starts fresh instead of inheriting the coin control send
    func testNormalSendOverTheCoinControlListStartsAFreshSession() throws {
        let (walletManager, sendFlowManager) = try makeSendFlowManager()
        defer { walletManager.close() }
        defer { sendFlowManager.close() }

        let cache = makeSendFlowManagerCache()
        let presenter = sendFlowManager.presenter
        let coinControlSend = SendRoute.coinControlSetAmount(id: walletManager.id, utxos: [])
        let normalSend = SendRoute.setAmount(id: walletManager.id, request: nil)

        var continued = router()
        continued.routes = [.coinControl(.list(walletManager.id)), .send(coinControlSend)]
        let coinControlManager = try XCTUnwrap(cache.ensureSendFlowManager(
            walletManager,
            presenter: presenter,
            router: continued,
            for: coinControlSend
        ))

        // Continue again from the list picks the same draft back up
        let resumed = try cache.ensureSendFlowManager(
            walletManager,
            presenter: presenter,
            router: continued,
            for: coinControlSend
        )
        XCTAssertTrue(resumed === coinControlManager)

        // a payment link opens a normal send on top of the list
        var linked = router()
        linked.routes = [.coinControl(.list(walletManager.id)), .send(normalSend)]
        let fresh = try XCTUnwrap(cache.ensureSendFlowManager(
            walletManager,
            presenter: presenter,
            router: linked,
            for: normalSend
        ))

        XCTAssertFalse(fresh === coinControlManager)
        XCTAssertFalse(coinControlManager.canApplyReconcileMessages, "the coin control draft is discarded")
        XCTAssertTrue(cache.cachedSendFlowManager(id: walletManager.id) === fresh)

        // and the normal send keeps its own session across its screens
        let same = try cache.ensureSendFlowManager(walletManager, presenter: presenter, router: linked, for: normalSend)
        XCTAssertTrue(same === fresh)

        // the replaced coin control screen finishing its setup late leaves the new send alone
        XCTAssertNil(try cache.ensureSendFlowManager(
            walletManager,
            presenter: presenter,
            router: linked,
            for: coinControlSend
        ))
        XCTAssertTrue(cache.cachedSendFlowManager(id: walletManager.id) === fresh)
        XCTAssertTrue(fresh.canApplyReconcileMessages)
    }
}

@MainActor
private final class TestSendFlowRouting: SendFlowRouting {
    func popRoute() {}

    func loadAndReset(to _: Route) {}
}

private final class TestSendFlowRustManager: SendFlowRustManaging {
    private let id: WalletId
    private let dispatchedActions = OSAllocatedUnfairLock(initialState: [SendFlowManagerAction]())

    var actions: [SendFlowManagerAction] {
        dispatchedActions.withLock { $0 }
    }

    init(walletId: WalletId) {
        self.id = walletId
    }

    func walletId() -> WalletId { id }
    func amountEntryMode() -> SendFlowAmountEntryMode { SendFlowAmountEntryMode(unit: .btc, fiatOrBtc: .btc) }
    func enteringFiatAmount() -> String { "" }
    func sendAmountFiat() -> String { "" }
    func sendAmountBtc() -> String { "" }
    func totalSpentInFiat() -> String { "" }
    func totalSpentInBtc() -> String { "" }
    func totalFeeString() -> String? { nil }
    func listenForUpdates(reconciler _: SendFlowManagerReconciler) {}
    func validateAddress(displayAlert _: Bool) -> Bool { false }
    func validateAmount(displayAlert _: Bool) -> Bool { false }
    func checkPrefilledAmount() -> Bool { false }

    func getCustomFeeOption(
        feeRate _: FeeRate,
        feeSpeed _: FeeSpeed
    ) async throws -> FeeRateOptionWithTotalFee {
        throw TestSendFlowRustManagerError.unexpectedCall
    }

    func waitForInit() async -> Bool { false }
    func amountExceedsBalance() -> Bool { false }
    func sanitizeBtcEnteringAmount(oldValue _: String, newValue _: String, unit _: BitcoinUnit) -> String? { nil }
    func sanitizeFiatEnteringAmount(oldValue _: String, newValue _: String) -> String? { nil }
    func utxos() -> [Utxo]? { nil }
    func maxSendMinusFees() -> Amount? { nil }
    func maxSendMinusFeesAndSmallUtxo() -> Amount? { nil }
    func amount() -> Amount { Amount.fromSat(sats: 0) }
    func transferDestinations() -> [TransferDestination] { [] }
    func transferRecipientPaying(address _: Address) -> TransferRecipient? { nil }
    func dispatch(action: SendFlowManagerAction) {
        dispatchedActions.withLock { $0.append(action) }
    }
}

@MainActor
private final class TestWalletManagerDelegate: WalletManagerDelegate {
    func reconcileAfterLabelsChanged(walletId _: WalletId) {}

    func showWalletAlert(_: AppAlertState) {}
}

private enum TestSendFlowRustManagerError: Error {
    case unexpectedCall
}
