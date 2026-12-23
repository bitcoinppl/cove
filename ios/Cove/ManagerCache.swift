import Foundation
import Observation

enum WalletManagerCacheLoadDecision: Equatable {
    case installLoaded
    case useCached
    case cancelLoaded

    static func resolve(
        token: WalletManagerCacheLoadToken,
        currentState: WalletManagerCacheState,
        cachedWalletId: WalletId?,
        hasCurrentWaiter: Bool = true
    ) -> Self {
        guard hasCurrentWaiter else {
            return .cancelLoaded
        }

        if cachedWalletId == token.targetId {
            return .useCached
        }

        if currentState.invalidated(token) {
            return .cancelLoaded
        }

        if currentState.managerGeneration != token.managerGeneration,
           cachedWalletId != nil
        {
            return .cancelLoaded
        }

        return .installLoaded
    }
}

enum WalletManagerCacheInvalidationScope: Equatable {
    case all
    case wallet(WalletId)
}

typealias SendFlowManagerFactory = (
    _ walletManager: WalletManager,
    _ presenter: SendFlowPresenter
) throws -> SendFlowManager

typealias WalletManagerLoadFactory = @MainActor (
    _ id: WalletId,
    _ delegate: WalletManagerDelegate
) async throws -> WalletManager

private final class WalletManagerLoadWaiter: @unchecked Sendable {
    private let lock = NSLock()
    private var isCancelled = false
    private let isCurrent: @MainActor () -> Bool

    init(isCurrent: @escaping @MainActor () -> Bool) {
        self.isCurrent = isCurrent
    }

    func cancel() {
        lock.withLock {
            isCancelled = true
        }
    }

    @MainActor
    func isCurrentWaiter() -> Bool {
        let isCancelled = lock.withLock { self.isCancelled }
        return !isCancelled && isCurrent()
    }
}

@MainActor
private final class WalletManagerLoadWaiterGroup {
    private var waiters: [UUID: WalletManagerLoadWaiter] = [:]

    func register(isCurrent: @escaping @MainActor () -> Bool) -> Registration {
        let id = UUID()
        let waiter = WalletManagerLoadWaiter(isCurrent: isCurrent)
        waiters[id] = waiter
        return Registration(group: self, id: id, waiter: waiter)
    }

    func hasCurrentWaiter() -> Bool {
        waiters.values.contains { $0.isCurrentWaiter() }
    }

    func unregister(id: UUID) {
        waiters.removeValue(forKey: id)
    }

    struct Registration {
        let group: WalletManagerLoadWaiterGroup
        let id: UUID
        let waiter: WalletManagerLoadWaiter
    }
}

private struct WalletManagerLoad {
    let id: UUID
    let waiters: WalletManagerLoadWaiterGroup
    let task: Task<WalletManager, Error>
}

struct WalletManagerCacheLoadToken: Equatable {
    let targetId: WalletId
    let managerGeneration: UInt64
    fileprivate let allInvalidationGeneration: UInt64
    fileprivate let targetInvalidationGeneration: UInt64
}

struct WalletManagerCacheState: Equatable {
    private(set) var managerGeneration: UInt64 = 0
    private var allInvalidationGeneration: UInt64 = 0
    private var walletInvalidationGenerations: [WalletId: UInt64] = [:]

    func loadToken(for targetId: WalletId) -> WalletManagerCacheLoadToken {
        WalletManagerCacheLoadToken(
            targetId: targetId,
            managerGeneration: managerGeneration,
            allInvalidationGeneration: allInvalidationGeneration,
            targetInvalidationGeneration: walletInvalidationGenerations[targetId, default: 0]
        )
    }

    func invalidated(_ token: WalletManagerCacheLoadToken) -> Bool {
        allInvalidationGeneration != token.allInvalidationGeneration
            || walletInvalidationGenerations[token.targetId, default: 0]
            != token.targetInvalidationGeneration
    }

    mutating func managerChanged() {
        managerGeneration &+= 1
    }

    mutating func invalidate(_ scope: WalletManagerCacheInvalidationScope) {
        switch scope {
        case .all:
            allInvalidationGeneration &+= 1
            walletInvalidationGenerations.removeAll(keepingCapacity: true)
        case let .wallet(id):
            walletInvalidationGenerations[id, default: 0] &+= 1
        }
    }
}

@Observable final class ManagerCache {
    private let logger = Log(id: "ManagerCache")

    @ObservationIgnored
    private let backgroundScanTaskHandler: BackgroundScanTaskHandler
    @ObservationIgnored
    private let makeSendFlowManager: SendFlowManagerFactory
    @ObservationIgnored
    private let loadWalletManager: WalletManagerLoadFactory
    @ObservationIgnored
    private var walletManagerLoads: [WalletId: WalletManagerLoad] = [:]
    @ObservationIgnored
    private var walletManagerCacheState = WalletManagerCacheState()
    @ObservationIgnored
    private var paymentWarnings: [WalletId: WalletManager.PaymentWarnings] = [:]

    private(set) var walletManager: WalletManager?
    private(set) var sendFlowManager: SendFlowManager?
    /// The kind of send the cached send flow manager was made for
    @ObservationIgnored
    private var sendFlowSessionKind: SendSessionKind?
    private(set) var keyTeleportManager: KeyTeleportManager?
    @ObservationIgnored
    weak var coinControlManager: CoinControlManager?

    init(
        backgroundScanTaskHandler: BackgroundScanTaskHandler,
        makeSendFlowManager: @escaping SendFlowManagerFactory = { walletManager, presenter in
            try SendFlowManager(
                walletManager.newSendFlowManager(),
                presenter: presenter
            )
        },
        loadWalletManager: @escaping WalletManagerLoadFactory = { id, delegate in
            try await WalletManager.load(id: id, delegate: delegate)
        }
    ) {
        self.backgroundScanTaskHandler = backgroundScanTaskHandler
        self.makeSendFlowManager = makeSendFlowManager
        self.loadWalletManager = loadWalletManager
    }

    func cachedWalletManager(id: WalletId) -> WalletManager? {
        guard let walletManager, walletManager.id == id else { return nil }
        return walletManager
    }

    func walletMetadata(id: WalletId, wallets: [WalletMetadata]) -> WalletMetadata? {
        if let walletManager = cachedWalletManager(id: id) {
            return walletManager.walletMetadata
        }

        return wallets.first(where: { $0.id == id })
    }

    @MainActor
    func ensureWalletManagerLoaded(
        id: WalletId,
        delegate: WalletManagerDelegate,
        isCurrent: @escaping @MainActor () -> Bool = { true }
    ) async throws -> WalletManager {
        guard isCurrent() else { throw CancellationError() }

        if let walletManager = cachedWalletManager(id: id) {
            logger.debug("found and using vm for \(id)")
            return walletManager
        }

        let load = walletManagerLoads[id] ?? startWalletManagerLoad(id: id, delegate: delegate)
        let waiter = load.waiters.register(isCurrent: isCurrent)
        defer {
            waiter.group.unregister(id: waiter.id)
        }

        logger.debug(
            "did not find vm for \(id), loading new vm: \(walletManager?.id ?? "none")"
        )

        let loadedWalletManager = try await withTaskCancellationHandler(
            operation: {
                try await load.task.value
            },
            onCancel: {
                waiter.waiter.cancel()
            }
        )
        try Task.checkCancellation()

        guard waiter.waiter.isCurrentWaiter() else {
            throw CancellationError()
        }

        guard let walletManager = cachedWalletManager(id: id),
              walletManager === loadedWalletManager
        else {
            throw CancellationError()
        }

        return walletManager
    }

    @MainActor
    private func startWalletManagerLoad(
        id: WalletId,
        delegate: WalletManagerDelegate
    ) -> WalletManagerLoad {
        let loadToken = walletManagerCacheState.loadToken(for: id)
        let loadId = UUID()
        let waiters = WalletManagerLoadWaiterGroup()
        let loadTask = Task { @MainActor [weak self] in
            guard let self else { throw CancellationError() }

            defer {
                if walletManagerLoads[id]?.id == loadId {
                    walletManagerLoads[id] = nil
                }
            }

            let loadedWalletManager = try await loadWalletManager(id, delegate)
            switch WalletManagerCacheLoadDecision.resolve(
                token: loadToken,
                currentState: walletManagerCacheState,
                cachedWalletId: walletManager?.id,
                hasCurrentWaiter: waiters.hasCurrentWaiter()
            ) {
            case .installLoaded:
                return installWalletManager(loadedWalletManager)
            case .useCached:
                loadedWalletManager.close()
                guard let walletManager = cachedWalletManager(id: id) else {
                    throw CancellationError()
                }

                return walletManager
            case .cancelLoaded:
                loadedWalletManager.close()
                throw CancellationError()
            }
        }

        let load = WalletManagerLoad(id: loadId, waiters: waiters, task: loadTask)
        walletManagerLoads[id] = load
        return load
    }

    private func installWalletManager(_ walletManager: WalletManager) -> WalletManager {
        if let existing = self.walletManager {
            if existing === walletManager {
                return walletManager
            }
            if existing.id == walletManager.id {
                walletManager.close()
                return existing
            }
        }

        let previousManager = self.walletManager
        backgroundScanTaskHandler.endInitialScanBackgroundTask()
        previousManager?.setInitialScanLifecycleChanged(nil)
        clearSendFlowManager()

        backgroundScanTaskHandler.observeInitialScanLifecycle(for: walletManager) { [weak self] in
            self?.walletManager
        }
        let warnings = paymentWarnings[walletManager.id] ?? WalletManager.PaymentWarnings()
        paymentWarnings[walletManager.id] = warnings
        walletManager.attachPaymentWarnings(warnings)

        self.walletManager = walletManager
        walletManagerCacheState.managerChanged()
        previousManager?.close()

        return walletManager
    }

    /// old callbacks keep only the previous queue and cannot look up a new session
    func clearPaymentWarnings() {
        paymentWarnings.removeAll()
    }

    func clearWalletManager(id: WalletId? = nil) {
        if id == nil {
            walletManagerCacheState.invalidate(.all)

            let hadWalletManager = walletManager != nil
            clearSendFlowManager()
            clearCoinControlManager()
            backgroundScanTaskHandler.endInitialScanBackgroundTask()
            walletManager?.setInitialScanLifecycleChanged(nil)
            let walletManager = self.walletManager
            self.walletManager = nil
            walletManager?.close()

            if hadWalletManager {
                walletManagerCacheState.managerChanged()
            }
            return
        }

        guard let id else { return }
        walletManagerCacheState.invalidate(.wallet(id))
        paymentWarnings[id] = nil
        clearSendFlowManager(id: id)
        clearCoinControlManager(id: id)

        if walletManager?.id == id {
            backgroundScanTaskHandler.endInitialScanBackgroundTask()
            walletManager?.setInitialScanLifecycleChanged(nil)
            let walletManager = self.walletManager
            self.walletManager = nil
            walletManagerCacheState.managerChanged()
            walletManager?.close()
        }
    }

    func cachedSendFlowManager(id: WalletId) -> SendFlowManager? {
        guard let sendFlowManager, sendFlowManager.id == id else { return nil }
        return sendFlowManager
    }

    /// Returns the wallet's send flow manager, creating it when the router still shows the
    /// requesting send route, or nil when it does not
    ///
    /// A send screen that is animating out still runs its tasks after the router dropped its
    /// route, and a manager it created there would outlive the flow with the unit and fiat mode
    /// the wallet had then, which the next send screen reused. The check is for that screen's own
    /// route, not any send for the wallet, so a screen another send replaced cannot close the new
    /// send's manager or take over its presenter
    ///
    /// A route that starts a different kind of send than the cached manager serves gets a new
    /// manager: a normal send opened while coin control's list keeps its draft starts fresh, and
    /// that draft is discarded
    func ensureSendFlowManager(
        _ walletManager: WalletManager,
        presenter: SendFlowPresenter,
        router: Router,
        for sendRoute: SendRoute
    ) throws -> SendFlowManager? {
        guard router.contains(.send(sendRoute)) else {
            logger.debug("send route for \(walletManager.id) is gone, not creating a SendFlowManager")
            return nil
        }

        let requestedKind = sendRoute.sessionKind()
        if let sendFlowManager = cachedSendFlowManager(id: walletManager.id),
           let sendFlowSessionKind,
           requestedKind == nil || requestedKind == sendFlowSessionKind
        {
            logger.debug("found and using sendflow manager for \(walletManager.id)")
            presenter.sessionKind = sendFlowSessionKind
            sendFlowManager.presenter = presenter
            return sendFlowManager
        }

        logger.debug("no SendFlowManager for \(walletManager.id) serves \(String(describing: requestedKind)), creating new")
        clearSendFlowManager()

        let sessionKind = requestedKind ?? .normal
        presenter.sessionKind = sessionKind

        let sendFlowManager = try makeSendFlowManager(walletManager, presenter)
        self.sendFlowManager = sendFlowManager
        sendFlowSessionKind = sessionKind
        return sendFlowManager
    }

    public func setCoinControlManager(_ manager: CoinControlManager) {
        coinControlManager = manager
    }

    public func clearCoinControlManager(_ manager: CoinControlManager) {
        if coinControlManager === manager {
            coinControlManager = nil
        }
    }

    func clearCoinControlManager(id: WalletId? = nil) {
        guard let coinControlManager, id == nil || coinControlManager.id == id else { return }

        self.coinControlManager = nil
        coinControlManager.close()
    }

    func ensureKeyTeleportManager(app: FfiApp) -> KeyTeleportManager {
        if let keyTeleportManager {
            return keyTeleportManager
        }

        let keyTeleportManager = KeyTeleportManager(app.newKeyTeleportManager())
        self.keyTeleportManager = keyTeleportManager
        return keyTeleportManager
    }

    func clearKeyTeleportManager() {
        guard let keyTeleportManager else { return }

        self.keyTeleportManager = nil
        keyTeleportManager.close()
    }

    func reconcileCoinControlManagerOwnership(router: Router) {
        guard coinControlManager != nil else { return }
        guard !router.containsCoinControlRoute else { return }

        clearCoinControlManager()
    }

    func reconcileKeyTeleportManagerOwnership(router: Router) {
        guard keyTeleportManager != nil else { return }
        guard !router.containsKeyTeleportRoute else { return }

        clearKeyTeleportManager()
    }

    func reconcileSendFlowManagerOwnership(router: Router) {
        guard let sendFlowManager else { return }
        guard !router.keepsSendFlow(for: sendFlowManager.id, kind: sendFlowSessionKind) else { return }

        clearSendFlowManager()
    }

    func reconcileRouteOwnedManagers(router: Router) {
        reconcileSendFlowManagerOwnership(router: router)
        reconcileCoinControlManagerOwnership(router: router)
        reconcileKeyTeleportManagerOwnership(router: router)
    }

    @MainActor
    public func reconcileAfterLabelsChanged(walletId: WalletId) {
        if let walletManager, walletManager.id == walletId {
            walletManager.reconcileAfterLabelsChanged()
        }

        if let coinControlManager, coinControlManager.id == walletId {
            Task { await coinControlManager.reloadLabels() }
        }

        if let sendFlowManager, sendFlowManager.id == walletId {
            sendFlowManager.reconcileAfterLabelsChanged()
        }
    }

    func clearSendFlowManager(id: WalletId? = nil) {
        guard id == nil || sendFlowManager?.id == id else { return }

        let sendFlowManager = self.sendFlowManager
        self.sendFlowManager = nil
        sendFlowSessionKind = nil
        sendFlowManager?.close()
    }

    func beginInitialScanBackgroundTaskIfNeeded() {
        backgroundScanTaskHandler.beginInitialScanBackgroundTaskIfNeeded(walletManager: walletManager)
    }

    func endInitialScanBackgroundTask() {
        backgroundScanTaskHandler.endInitialScanBackgroundTask()
    }
}

extension Router {
    var containsCoinControlRoute: Bool {
        self.default.isCoinControlRoute || routes.contains { $0.isCoinControlRoute }
    }

    var containsKeyTeleportRoute: Bool {
        self.default.isKeyTeleportRoute || routes.contains { $0.isKeyTeleportRoute }
    }

    func contains(_ route: Route) -> Bool {
        self.default == route || routes.contains(route)
    }

    func containsSendRoute(for id: WalletId) -> Bool {
        self.default.isSendRoute(for: id) || routes.contains { $0.isSendRoute(for: id) }
    }

    /// The routes for a replacement send, or nil when the route continues the current stack
    func routesReplacingOpenSend(with route: Route) -> [Route]? {
        guard case .send = route else { return nil }
        return RouteFactory().routesReplacingOpenSend(routes: routes, route: route)
    }

    /// Whether the wallet's send flow is still in use: a send route, or, for a coin control send,
    /// the coin control list it was opened from, which goes back to the same send with its
    /// recipient and fee kept
    ///
    /// A normal send opened over the list, such as from a payment link, ends when the user goes
    /// back to the list, so the next send never inherits its amount and fee
    func keepsSendFlow(for id: WalletId, kind: SendSessionKind?) -> Bool {
        if containsSendRoute(for: id) { return true }
        guard kind == .coinControl else { return false }

        return self.default.isCoinControlRoute(for: id) || routes.contains { $0.isCoinControlRoute(for: id) }
    }
}

private extension Route {
    var isCoinControlRoute: Bool {
        if case .coinControl = self {
            return true
        }
        return false
    }

    var isKeyTeleportRoute: Bool {
        if case .keyTeleport = self { return true }
        return false
    }

    func isSendRoute(for id: WalletId) -> Bool {
        guard case let .send(sendRoute) = self else { return false }
        return sendRoute.id() == id
    }

    func isCoinControlRoute(for id: WalletId) -> Bool {
        guard case let .coinControl(coinControlRoute) = self else { return false }
        return coinControlRoute.id() == id
    }
}
