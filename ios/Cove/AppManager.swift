import MijickPopups
import Observation
import SwiftUI

private let walletModeChangeDelayMs = 250

enum LoadAndResetPreparationOutcome {
    case ready
    case redirected
}

enum WalletTargetPreparationOutcome {
    case ready(WalletManager)
    case redirected
}

private enum CorruptedWalletDeletionCall {
    case initial(walletId: WalletId)
    case retry(CorruptedWalletDeletionRetry)

    var walletId: WalletId {
        switch self {
        case let .initial(walletId):
            walletId
        case let .retry(retry):
            retry.walletId
        }
    }
}

struct WalletTransitionRecoveryPlan {
    private(set) var attemptedIds: [WalletId] = []

    mutating func recordAttempt(_ id: WalletId) {
        guard !attemptedIds.contains(id) else { return }
        attemptedIds.append(id)
    }

    func candidates(cachedWalletId: WalletId?, displayedIds: [WalletId]) -> [WalletId] {
        let orderedIds = [cachedWalletId].compactMap(\.self) + displayedIds

        return orderedIds.reduce(into: []) { candidates, id in
            guard !attemptedIds.contains(id), !candidates.contains(id) else { return }
            candidates.append(id)
        }
    }
}

/// One uninterrupted use of one wallet mode
///
/// Every mode switch and every wipe starts another, so main, decoy and main again are three
/// sessions. Async work that ends in an alert, a sheet or a route captures the session it starts in
/// and checks it with `AppManager.isCurrentSession(_:)` before it shows its result
struct WalletSession: Equatable {
    private let id = UUID()
}

struct CorruptedWalletDeletionRetry: Equatable {
    let walletId: WalletId
    let attemptId: ShutdownAttemptId
}

@Observable final class AppManager: FfiReconcile {
    static let shared = makeShared()

    private let logger = Log(id: "AppManager")

    var rust: FfiApp
    var router: Router
    var database: Database
    var navigationCoordinator: NavigationCoordinator
    var managerCache: ManagerCache
    var wallets: [WalletMetadata] = []
    var isSidebarVisible = false
    var isNavigationSettled: Bool {
        navigationCoordinator.isNavigationSettled
    }

    var asyncRuntimeReady = false

    var alertState: TaggedItem<AppAlertState>? = .none {
        didSet { alertChanges &+= 1 }
    }

    /// Counts every alert change, dismissals included, so async work can tell an alert came and went
    @ObservationIgnored private(set) var alertChanges = 0

    var sheetState: TaggedItem<AppSheetState>? = .none

    @ObservationIgnored private(set) var walletSession = WalletSession()

    var corruptedWalletDeletionRetry: CorruptedWalletDeletionRetry?

    /// tracks if current screen is scrolled past header for adaptive nav styling
    var isPastHeader = false

    var needsOnboarding = true
    var selectedNetwork = Database().globalConfig().selectedNetwork()

    var colorSchemeSelection = Database().globalConfig().colorScheme()
    var selectedNode = Database().globalConfig().selectedNode()
    var selectedFiatCurrency = Database().globalConfig().selectedFiatCurrency()
    var payjoinFeeHelp = Database().globalConfig().payjoinFeeHelp()

    var nfcReader = NFCReader()
    var nfcWriter = NFCWriter()
    var tapSignerNfc: TapSignerNFC?

    /// Whether any NFC reader, writer or TAPSIGNER session has a scan open, including one a
    /// screen owns, which makes the app inactive while its system sheet is up
    var isNfcOperationActive: Bool {
        NfcScanRegistry.isAnyScanning
    }

    var prices: PriceResponse?
    var fees: FeeResponse?

    @MainActor
    var isLoading = false

    /// changed when route is reset, to clear lifecycle view state
    var routeId = UUID()

    /// AppManager is the sole owner of the live wallet manager used by wallet-backed routes.
    var walletManager: WalletManager? {
        managerCache.walletManager
    }

    var sendFlowManager: SendFlowManager? {
        managerCache.sendFlowManager
    }

    var coinControlManager: CoinControlManager? {
        managerCache.coinControlManager
    }

    public var colorScheme: ColorScheme? {
        switch colorSchemeSelection {
        case .light:
            .light
        case .dark:
            .dark
        case .system:
            nil
        }
    }

    private static func makeShared() -> AppManager {
        requireBootstrapComplete()
        return AppManager()
    }

    private static func requireBootstrapComplete() {
        if ProcessInfo.processInfo.environment["XCODE_RUNNING_FOR_PREVIEWS"] == "1" {
            return
        }

        let step = bootstrapProgress()
        guard step == .complete else {
            fatalError("AppManager initialized before bootstrap completed: \(step)")
        }
    }

    private init() {
        logger.debug("Initializing AppManager")

        let rust = FfiApp()
        let state = rust.state()

        router = state.router
        self.rust = rust
        navigationCoordinator = NavigationCoordinator(routeClient: rust)
        managerCache = ManagerCache(backgroundScanTaskHandler: BackgroundScanTaskHandler())
        database = Database()
        wallets = Self.readWallets(database, logger: logger)
        needsOnboarding = rust.needsOnboarding()

        // set the cached prices and fees
        prices = try? rust.prices()
        fees = try? rust.fees()

        self.rust.listenForUpdates(updater: self)
    }

    func showInitialScanIncompleteAlert() {
        alertState = .init(.general(
            title: String(localized: "Initial Scan Incomplete"),
            message: String(localized: "Can't send until initial scan completes.")
        ))
    }

    func cachedWalletManager(id: WalletId) -> WalletManager? {
        managerCache.cachedWalletManager(id: id)
    }

    func walletMetadata(id: WalletId) -> WalletMetadata? {
        managerCache.walletMetadata(id: id, wallets: wallets)
    }

    @MainActor
    func ensureWalletManagerLoaded(
        id: WalletId,
        isCurrent: @escaping @MainActor () -> Bool = { true }
    ) async throws -> WalletManager {
        try await managerCache.ensureWalletManagerLoaded(
            id: id,
            delegate: self,
            isCurrent: isCurrent
        )
    }

    func beginInitialScanBackgroundTaskIfNeeded() {
        managerCache.beginInitialScanBackgroundTaskIfNeeded()
    }

    func endInitialScanBackgroundTask() {
        managerCache.endInitialScanBackgroundTask()
    }

    func cachedSendFlowManager(id: WalletId) -> SendFlowManager? {
        managerCache.cachedSendFlowManager(id: id)
    }

    func ensureSendFlowManager(
        _ walletManager: WalletManager,
        presenter: SendFlowPresenter,
        for sendRoute: SendRoute
    ) throws -> SendFlowManager? {
        try managerCache.ensureSendFlowManager(
            walletManager,
            presenter: presenter,
            router: router,
            for: sendRoute
        )
    }

    public func setCoinControlManager(_ manager: CoinControlManager) {
        managerCache.setCoinControlManager(manager)
    }

    public func clearCoinControlManager(_ manager: CoinControlManager) {
        managerCache.clearCoinControlManager(manager)
    }

    @MainActor
    public func reconcileAfterLabelsChanged(walletId: WalletId) {
        managerCache.reconcileAfterLabelsChanged(walletId: walletId)
    }

    public var fullVersionId: String {
        let appVersion = Bundle.main.infoDictionary?["CFBundleShortVersionString"] as? String ?? ""
        let buildNumber = Bundle.main.infoDictionary?["CFBundleVersion"] as? String ?? ""
        return "v\(appVersion) (\(rust.gitShortHash())-\(buildNumber))"
    }

    func clearWalletManager(id: WalletId? = nil) {
        managerCache.clearWalletManager(id: id)
    }

    /// Reset the manager state
    @MainActor
    public func reset() {
        // a mode switch resets the app before the lock opens, so an alert raised in the other
        // mode, such as a Cloud Backup result for the main wallets, never shows in this one
        clearSession()

        database = Database()
        needsOnboarding = rust.needsOnboarding()

        let globalConfig = database.globalConfig()
        selectedNetwork = globalConfig.selectedNetwork()
        colorSchemeSelection = globalConfig.colorScheme()
        selectedNode = globalConfig.selectedNode()
        selectedFiatCurrency = globalConfig.selectedFiatCurrency()
        payjoinFeeHelp = globalConfig.payjoinFeeHelp()
        wallets = Self.readWallets(database, logger: logger)

        router = rust.state().router
        routeId = UUID()
    }

    /// Whether no mode switch or wipe has happened since `session` was captured
    func isCurrentSession(_ session: WalletSession) -> Bool {
        session == walletSession
    }

    @MainActor
    private func clearSession() {
        // before the cancellations below, whose failures belong to the session that ends here
        walletSession = WalletSession()

        managerCache.clearPaymentWarnings()
        navigationCoordinator.reset()
        corruptedWalletDeletionRetry = nil

        clearWalletManager()
        clearKeyTeleportManager()

        // a mode switch must not leave the previous mode's NFC session running
        tapSignerNfc?.cancel()
        tapSignerNfc = nil

        // an open alert or sheet can name the previous mode's wallets
        alertState = .none
        sheetState = .none
    }

    /// Reload wallets from database (e.g. after cloud restore)
    func reloadWallets() {
        wallets = Self.readWallets(database, logger: logger)
        clearWalletManager()
    }

    var currentRoute: Route {
        router.routes.last ?? router.default
    }

    var hasWallets: Bool {
        rust.hasWallets()
    }

    var numberOfWallets: Int {
        Int(rust.numWallets())
    }

    /// this will select the wallet and reset the route to the selectedWalletRoute
    func selectWallet(_ id: WalletId) {
        do {
            try selectWalletOrThrow(id)
        } catch {
            Log.error("Unable to select wallet \(id), error: \(error)")
        }
    }

    func selectWalletOrThrow(_ id: WalletId) throws {
        try navigationCoordinator.selectWallet(
            id,
            router: router,
            isSidebarVisible: &isSidebarVisible
        )
    }

    private func selectWalletWithoutNavigationGeneration(_ id: WalletId) throws {
        try navigationCoordinator.selectWallet(
            id,
            router: router,
            isSidebarVisible: &isSidebarVisible,
            advancesGeneration: false
        )
    }

    func trySelectLatestOrNewWallet() {
        do {
            try selectLatestOrNewWallet()
        } catch {
            Log.error("Unable to select latest wallet, error: \(error)")
        }
    }

    func selectLatestOrNewWallet() throws {
        try navigationCoordinator.selectLatestOrNewWallet(isSidebarVisible: &isSidebarVisible)
    }

    func toggleSidebar() {
        isSidebarVisible.toggle()
    }

    func loadWallets() {
        wallets = Self.readWallets(database, logger: logger)
    }

    /// Reads the wallet list for the selected network and mode, logging a failed read
    ///
    /// A failed read still shows an empty list, so the log is the only trace of why wallets
    /// disappeared
    private static func readWallets(_ database: Database, logger: Log) -> [WalletMetadata] {
        do {
            return try database.wallets().all()
        } catch {
            logger.error("failed to read wallet list: \(error)")
            return []
        }
    }

    func moveWallets(from source: IndexSet, to destination: Int) {
        var reordered = wallets
        reordered.move(fromOffsets: source, toOffset: destination)

        reorderWallets(walletIds: reordered.map(\.id))
    }

    func reorderWallets(walletIds: [WalletId]) {
        let walletsById = Dictionary(uniqueKeysWithValues: wallets.map { ($0.id, $0) })
        let currentWalletIds = Set(wallets.map(\.id))
        let requestedWalletIds = Set(walletIds)
        let reordered = walletIds.compactMap { walletsById[$0] }

        if walletIds.count == wallets.count, requestedWalletIds == currentWalletIds {
            wallets = reordered
        }

        do {
            wallets = try database.wallets().reorderWallets(walletIds: walletIds)
        } catch {
            logger.error("Unable to reorder wallets: \(error)")
            loadWallets()
        }
    }

    func reconcileRouteOwnedManagers() {
        managerCache.reconcileRouteOwnedManagers(router: router)
    }

    private func restoreExistingRouteIfPresent(_ target: Route) -> Bool {
        if router.default == target {
            if !router.routes.isEmpty {
                setRoute([])
            }
            return true
        }

        guard let existingIndex = router.routes.firstIndex(of: target) else {
            return false
        }

        let routesThroughExisting = Array(router.routes.prefix(through: existingIndex))
        if routesThroughExisting != router.routes {
            setRoute(routesThroughExisting)
        }

        return true
    }

    func scanQr() {
        navigationCoordinator.advanceNavigationGeneration()
        sheetState = TaggedItem(.qr)
    }

    func scanNfc() {
        navigationCoordinator.scanNfc {
            self.nfcReader.scan()
        }
    }

    @MainActor
    func resetRoute(to routes: [Route]) {
        navigationCoordinator.resetRoute(to: routes)
    }

    func resetRoute(to route: Route) {
        navigationCoordinator.resetRoute(to: route)
    }

    @MainActor
    func loadAndReset(to route: Route) {
        navigationCoordinator.loadAndReset(to: route)
    }

    func closeSidebarAndSelectWallet(_ id: WalletId) {
        closeSidebarThenNavigate {
            do {
                try self.navigationCoordinator.selectWallet(
                    id,
                    router: self.router,
                    isSidebarVisible: &self.isSidebarVisible,
                    advancesGeneration: false
                )
            } catch {
                Log.error("Unable to select wallet \(id), error: \(error)")
            }
        }
    }

    func closeSidebarAndOpenNewWallet() {
        closeSidebarThenNavigate {
            if self.hasWallets {
                self.pushRouteWithoutNavigationGeneration(RouteFactory().newWalletSelect())
            } else {
                self.navigationCoordinator.resetRoute(
                    to: [RouteFactory().newWalletSelect()],
                    advancesGeneration: false
                )
            }
        }
    }

    func closeSidebarAndOpenSettings(_ route: SettingsRoute) {
        closeSidebarThenNavigate {
            self.pushRouteWithoutNavigationGeneration(.settings(route))
        }
    }

    /// The sidebar already advanced the generation when it started closing
    private func pushRouteWithoutNavigationGeneration(_ route: Route) {
        changeNavigation { router, isSidebarVisible in
            navigationCoordinator.pushRoute(
                route,
                router: &router,
                isSidebarVisible: &isSidebarVisible,
                advancesGeneration: false,
                reconcileRouteOwnership: reconcileRouteOwnedManagers(router:)
            )
        }
    }

    func closeSidebarAndScanNfc() {
        closeSidebarThenNavigate {
            self.navigationCoordinator.scanNfc(advancesGeneration: false) {
                self.nfcReader.scan()
            }
        }
    }

    private func closeSidebarThenNavigate(_ action: @escaping @MainActor () -> Void) {
        navigationCoordinator.closeSidebarThenNavigate(
            isSidebarVisible: &isSidebarVisible,
            action: action
        )
    }

    @MainActor
    func captureLoadAndResetGeneration() -> GenerationToken {
        navigationCoordinator.captureLoadAndResetGeneration()
    }

    @MainActor
    func prepareLoadAndResetTarget(
        generation: GenerationToken,
        routes: [Route]
    ) async throws -> LoadAndResetPreparationOutcome {
        guard case let .selectedWallet(id) = routes.first else { return .ready }

        switch try await prepareWalletTarget(id: id, generation: generation) {
        case .ready:
            return .ready
        case .redirected:
            return .redirected
        }
    }

    @MainActor
    func prepareSelectedWallet(
        id: WalletId,
        generation: GenerationToken
    ) async throws -> WalletTargetPreparationOutcome {
        try await prepareWalletTarget(id: id, generation: generation)
    }

    @MainActor
    private func prepareWalletTarget(
        id: WalletId,
        generation: GenerationToken
    ) async throws -> WalletTargetPreparationOutcome {
        let session = walletSession
        var recoveryPlan = WalletTransitionRecoveryPlan()
        var candidateId = id

        while true {
            recoveryPlan.recordAttempt(candidateId)

            do {
                let manager = try await ensureWalletManagerLoaded(id: candidateId) {
                    self.navigationCoordinator.isNavigationGenerationCurrent(generation)
                }

                guard navigationCoordinator.isNavigationGenerationCurrent(generation) else {
                    throw CancellationError()
                }

                if candidateId == id {
                    return .ready(manager)
                }

                do {
                    try selectWalletWithoutNavigationGeneration(candidateId)
                    return .redirected
                } catch {
                    logger.error("Unable to select recovery wallet \(candidateId): \(error)")
                }
            } catch is CancellationError {
                throw CancellationError()
            } catch {
                guard isCurrentSession(session) else { throw CancellationError() }

                handleWalletPreparationError(error, walletId: candidateId)
                guard walletPreparationFailureAllowsFallback(error) else { throw error }
            }

            guard let nextId = recoveryPlan.candidates(
                cachedWalletId: walletManager?.id,
                displayedIds: wallets.map(\.id)
            ).first else {
                recoverFromExhaustedWalletTransition(generation: generation)
                return .redirected
            }

            candidateId = nextId
        }
    }

    @MainActor
    private func handleWalletPreparationError(_ error: Error, walletId: WalletId) {
        if case let WalletManagerError.DatabaseCorruption(corruptedId) = error {
            logger.error("Wallet database corrupted for \(corruptedId)")
            alertState = TaggedItem(
                .walletDatabaseCorrupted(walletId: corruptedId)
            )
            return
        }

        logger.error("Unable to prepare wallet \(walletId): \(error)")
    }

    private func walletPreparationFailureAllowsFallback(_ error: Error) -> Bool {
        switch error {
        case WalletManagerError.WalletDoesNotExist,
             WalletManagerError.DatabaseCorruption:
            true
        default:
            false
        }
    }

    @MainActor
    private func recoverFromExhaustedWalletTransition(generation: GenerationToken) {
        guard navigationCoordinator.isNavigationGenerationCurrent(generation) else { return }

        do {
            try database.globalConfig().clearSelectedWallet()
        } catch {
            logger.error("Unable to clear selected wallet after recovery exhausted: \(error)")
        }

        clearWalletManager()
        resetRoute(to: .newWallet(.select))
    }

    @MainActor
    func resetAfterLoadingIfCurrent(generation: GenerationToken, route: Route, nextRoute: [Route]) {
        navigationCoordinator.resetAfterLoadingIfCurrent(
            generation: generation,
            route: route,
            nextRoute: nextRoute,
            router: router
        )
    }

    func reconcile(message: AppStateReconcileMessage) {
        DispatchQueue.main.async { [weak self] in
            guard let self else { return }
            // only the case name: route messages can carry UTXO labels, TAPSIGNER PINs and signed
            // transactions
            logger.debug("Update: \(String(describing: message).prefix { $0 != "(" })")

            apply(message)
        }
    }

    @MainActor
    private func apply(_ message: AppStateReconcileMessage) {
        switch message {
        case .routeUpdated, .pushedRoute, .defaultRouteChanged:
            applyNavigationMessage(message)
        case .databaseUpdated, .colorSchemeChanged, .selectedNodeChanged,
             .selectedNetworkChanged, .fiatPricesChanged, .feesChanged, .fiatCurrencyChanged,
             .payjoinFeeHelpChanged:
            applyConfigurationMessage(message)
        case .walletModeChanged, .walletsChanged, .clearCachedWalletManager,
             .showLoadingPopup, .hideLoadingPopup:
            applyWalletPresentationMessage(message)
        }
    }

    @MainActor
    private func applyNavigationMessage(_ message: AppStateReconcileMessage) {
        switch message {
        case let .routeUpdated(routes):
            changeNavigation { router, _ in
                navigationCoordinator.applyRouteUpdated(
                    routes: routes,
                    router: &router,
                    reconcileRouteOwnership: reconcileRouteOwnedManagers(router:)
                )
            }

        case let .pushedRoute(route):
            changeNavigation { router, isSidebarVisible in
                navigationCoordinator.applyPushedRoute(
                    route,
                    router: &router,
                    isSidebarVisible: &isSidebarVisible,
                    reconcileRouteOwnership: reconcileRouteOwnedManagers(router:)
                )
            }

        case let .defaultRouteChanged(route, nestedRoutes):
            var routeId = routeId
            changeNavigation { router, _ in
                navigationCoordinator.applyDefaultRouteChanged(
                    route: route,
                    nestedRoutes: nestedRoutes,
                    router: &router,
                    routeId: &routeId,
                    reconcileRouteOwnership: reconcileRouteOwnedManagers(router:)
                )
            }

            self.routeId = routeId

        default:
            preconditionFailure("Expected an app navigation reconcile message")
        }
    }

    public func dispatch(action: AppAction) {
        // only the case name: routes can carry TAPSIGNER PINs and signed transactions
        let actionKind = String(describing: action).prefix { $0 != "(" }
        logger.debug("dispatch \(actionKind)")

        do {
            try rust.dispatch(action: action)
        } catch {
            logger.error("Unable to dispatch app action \(actionKind), error: \(error)")
        }
    }
}

// MARK: navigation

extension AppManager {
    func pushRoute(_ route: Route) {
        if route.keyTeleportFlowDirection != nil, restoreExistingRouteIfPresent(route) {
            return
        }

        if let routes = router.routesReplacingOpenSend(with: route) {
            // the intermediate loading route releases the draft even for an identical recipient
            resetRoute(to: RouteFactory().loadAndResetNestedTo(defaultRoute: router.default, nestedRoutes: routes))
            return
        }

        changeNavigation { router, isSidebarVisible in
            navigationCoordinator.pushRoute(
                route,
                router: &router,
                isSidebarVisible: &isSidebarVisible,
                reconcileRouteOwnership: reconcileRouteOwnedManagers(router:)
            )
        }
    }

    func pushRoutes(_ routes: [Route]) {
        changeNavigation { router, isSidebarVisible in
            navigationCoordinator.pushRoutes(
                routes,
                router: &router,
                isSidebarVisible: &isSidebarVisible,
                reconcileRouteOwnership: reconcileRouteOwnedManagers(router:)
            )
        }
    }

    func popRoute() {
        changeNavigation { router, _ in
            navigationCoordinator.popRoute(router: &router, reconcileRouteOwnership: reconcileRouteOwnedManagers(router:))
        }
    }

    func setRoute(_ routes: [Route]) {
        changeNavigation { router, _ in
            navigationCoordinator.setRoute(routes, router: &router, reconcileRouteOwnership: reconcileRouteOwnedManagers(router:))
        }
    }

    /// Runs a navigation change on copies of the router and sidebar state, then stores them
    ///
    /// An inout argument keeps exclusive access to an observed property for the whole call, and
    /// any observed write meanwhile, such as a second inout argument's willSet or the route owned
    /// manager reconcile, can make SwiftUI redraw synchronously when the change runs outside a
    /// view update, as it does after an async broadcast. A view that reads `router` in that
    /// redraw would crash on the exclusivity conflict
    private func changeNavigation(_ change: (inout Router, inout Bool) -> Void) {
        var router = router
        var isSidebarVisible = isSidebarVisible
        change(&router, &isSidebarVisible)

        self.router = router
        if self.isSidebarVisible != isSidebarVisible {
            self.isSidebarVisible = isSidebarVisible
        }
    }

    private func reconcileRouteOwnedManagers(router: Router) {
        managerCache.reconcileRouteOwnedManagers(router: router)
    }
}

@MainActor
extension AppManager {
    private func applyConfigurationMessage(_ message: AppStateReconcileMessage) {
        switch message {
        case .databaseUpdated:
            database = Database()
            needsOnboarding = rust.needsOnboarding()

        case let .colorSchemeChanged(colorSchemeSelection):
            self.colorSchemeSelection = colorSchemeSelection

        case let .selectedNodeChanged(node):
            selectedNode = node

        case let .selectedNetworkChanged(network):
            selectedNetwork = network
            loadWallets()

        case let .fiatPricesChanged(prices):
            self.prices = prices

        case let .feesChanged(fees):
            self.fees = fees

        case let .fiatCurrencyChanged(fiatCurrency):
            selectedFiatCurrency = fiatCurrency
            refreshWalletFiatValues()

        case let .payjoinFeeHelpChanged(payjoinFeeHelp):
            self.payjoinFeeHelp = payjoinFeeHelp

        default:
            preconditionFailure("Expected an app configuration reconcile message")
        }
    }

    private func refreshWalletFiatValues() {
        guard let walletManager else { return }

        Task {
            await walletManager.forceWalletScan()
            await walletManager.updateWalletBalance()
        }
    }

    private func applyWalletPresentationMessage(_ message: AppStateReconcileMessage) {
        switch message {
        case .walletModeChanged:
            isLoading = true
            loadWallets()

            Task {
                try? await Task.sleep(for: .milliseconds(walletModeChangeDelayMs))
                await MainActor.run {
                    withAnimation { self.isLoading = false }
                }
            }

        case .walletsChanged:
            wallets = Self.readWallets(database, logger: logger)

        case let .clearCachedWalletManager(walletId):
            clearWalletManager(id: walletId)

        case .showLoadingPopup:
            Task { await MiddlePopup(state: .loading).present() }

        case .hideLoadingPopup:
            Task { await PopupStack.dismissAllPopups() }

        default:
            preconditionFailure("Expected an app wallet presentation reconcile message")
        }
    }
}

extension AppManager {
    var keyTeleportManager: KeyTeleportManager? {
        managerCache.keyTeleportManager
    }

    func ensureKeyTeleportManager() -> KeyTeleportManager {
        managerCache.ensureKeyTeleportManager(app: rust)
    }

    func clearKeyTeleportManager() {
        managerCache.clearKeyTeleportManager()
    }

    @MainActor
    @discardableResult
    func startKeyTeleportSend(walletId: WalletId) -> Bool {
        let activeDirections = [router.default.keyTeleportFlowDirection]
            + router.routes.map(\.keyTeleportFlowDirection)
            + [keyTeleportManager?.flowDirection]
        guard KeyTeleportSendStartDecision.resolve(
            activeDirections: activeDirections.compactMap(\.self)
        ) == .start else {
            alertState = .init(
                .general(
                    title: "KeyTeleport Session Active",
                    message: "Finish the active KeyTeleport session before starting another transfer."
                )
            )
            return false
        }

        let keyTeleportManager = ensureKeyTeleportManager()
        keyTeleportManager.dispatch(.startSendFromWallet(walletId))
        navigateToKeyTeleport(.send)

        return true
    }

    func hideSensitiveKeyTeleportReveals() {
        keyTeleportManager?.hideSensitiveReveals()
    }

    func navigateToKeyTeleport(_ route: KeyTeleportRoute) {
        pushRoute(.keyTeleport(route))
    }
}

/// Wipe handling, kept out of the class body because that body is at the SwiftLint length limit
@MainActor
extension AppManager {
    /// Apply the committed post-wipe state from Rust before authentication is released
    ///
    /// Rust decides what a wiped app looks like; this only clears iOS-owned presentation state
    func applyWipeCompletion(_ completion: FullWipeCompletion) async {
        isSidebarVisible = false
        isLoading = false
        isPastHeader = false
        clearSession()

        database = Database()
        needsOnboarding = completion.needsOnboarding
        selectedNetwork = completion.selectedNetwork
        colorSchemeSelection = completion.colorScheme
        selectedNode = completion.selectedNode
        selectedFiatCurrency = completion.fiatCurrency
        payjoinFeeHelp = completion.payjoinFeeHelp
        wallets = completion.wallets
        router = completion.router
        routeId = UUID()

        await PopupStack.dismissAllPopups()
    }
}

/// Corrupted wallet deletion, kept out of the class body because that body is at the SwiftLint
/// length limit
extension AppManager {
    func deleteCorruptedWallet(id: WalletId) {
        performCorruptedWalletDeletion(.initial(walletId: id))
    }

    func retryCorruptedWalletDeletion(_ retry: CorruptedWalletDeletionRetry) {
        performCorruptedWalletDeletion(.retry(retry))
    }

    func cancelCorruptedWalletDeletion(_ retry: CorruptedWalletDeletionRetry) {
        rust.cancelWalletDeletionAttempt(attemptId: retry.attemptId)
        if corruptedWalletDeletionRetry == retry {
            corruptedWalletDeletionRetry = nil
        }

        alertState = nil
        trySelectLatestOrNewWallet()
    }

    func cancelWalletDeletionAttempt(_ attemptId: ShutdownAttemptId) {
        rust.cancelWalletDeletionAttempt(attemptId: attemptId)
    }

    private func performCorruptedWalletDeletion(_ call: CorruptedWalletDeletionCall) {
        let session = walletSession

        Task { @MainActor in
            do {
                switch call {
                case let .initial(walletId):
                    try await rust.deleteCorruptedWallet(id: walletId)
                case let .retry(retry):
                    try await rust.retryDeleteCorruptedWallet(
                        id: retry.walletId,
                        attemptId: retry.attemptId
                    )
                }

                guard isCurrentSession(session) else { return }

                corruptedWalletDeletionRetry = nil
            } catch is CancellationError {
                return
            } catch let AppError.WalletLifecycle(.shutdownBlocked(attemptId, _, _)) {
                // no alert is left to retry or cancel this attempt from
                guard isCurrentSession(session) else {
                    rust.cancelWalletDeletionAttempt(attemptId: attemptId)
                    return
                }

                corruptedWalletDeletionRetry = CorruptedWalletDeletionRetry(
                    walletId: call.walletId,
                    attemptId: attemptId
                )
                alertState = .init(
                    .walletDatabaseCorrupted(walletId: call.walletId)
                )
            } catch {
                logger.error("Unable to delete corrupted wallet: \(error)")
                guard isCurrentSession(session) else { return }

                corruptedWalletDeletionRetry = nil
                alertState = .init(
                    .general(
                        title: String(localized: "Unable to Delete Wallet"),
                        message: String(localized: "Cove could not delete this wallet. Try again.")
                    )
                )
            }
        }
    }
}

extension AppManager: WalletManagerDelegate {
    func showWalletAlert(_ alertState: AppAlertState) {
        self.alertState = .init(alertState)
    }
}

// MARK: - TAPSIGNER

extension AppManager {
    public func findTapSignerWallet(_ ts: TapSigner) -> WalletMetadata? {
        rust.findTapSignerWallet(tapSigner: ts)
    }

    public func getTapSignerBackup(_ ts: TapSigner) throws -> Data? {
        try rust.getTapSignerBackup(tapSigner: ts)
    }

    public func saveTapSignerBackup(_ ts: TapSigner, _ backup: Data) -> Bool {
        rust.saveTapSignerBackup(tapSigner: ts, backup: backup)
    }
}
