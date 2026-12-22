@testable import Cove
import CoveCore
import SwiftUI
import XCTest

/// The wallet, app lock and requests the external request tests share
///
/// Runs in the app host against the real auth and app managers and the wallet database. Every
/// wallet is made from published test vectors and deleted afterwards
@MainActor
class ExternalRequestTestCase: XCTestCase {
    static let pin = "975310"

    /// BIP39's published test vectors, never used for funds, with the fingerprints their wallets get
    static let ownWords = "legal winner thank year wave sausage worth useful legal winner thank yellow"
    static let requestedWords = "letter advice cage absurd amount doctor acoustic avoid letter advice cage above"

    static let paymentAddress = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm"
    static let paymentSats: UInt64 = 12345

    /// The receiver request from the KeyTeleport documentation
    static let receiverRequest =
        "https://keyteleport.com/#B$2R0100VHT2AGUUH7KUZUUSTOWOIWHJX3XM7GA2N4BHQOXDFHXLVHVA7K6ZO"

    static let labelText = "Lunch from a file"
    static let labelledTxid = String(repeating: "ab", count: 32)

    // MARK: - Requests

    /// Opens a link or file and returns the work it leaves running, which hasn't begun yet
    func openStartingWork(_ url: URL) throws -> Task<Void, Never> {
        let earlier = ScanManager.shared.startedWork
        try openUnlocked(url)
        let work = try XCTUnwrap(ScanManager.shared.startedWork)
        XCTAssertNotEqual(work, earlier, "\(url.lastPathComponent) should leave work running")
        return work
    }

    /// Opens a link or file in the unlocked app
    func openUnlocked(_ url: URL) throws {
        try ScanManager.shared.handleOpenURL(url, in: startSession(AuthManager.shared))
    }

    func startSession(_ auth: AuthManager) throws -> UnlockedSession {
        let session = try XCTUnwrap(UnlockedSession(auth, arrival: .now))
        XCTAssertTrue(session.isCurrent)
        return session
    }

    /// Opens the lock the way the lock screen does once Face ID succeeds, without its system prompt
    func unlockWithFaceID(_ auth: AuthManager) {
        XCTAssertEqual(auth.lockState, .locked, "there should be a lock to open")
        auth.appLockState.wrappedValue = .unlocked
        XCTAssertEqual(auth.lockState, .unlocked)
    }

    func assertOffersToPay(_ app: AppManager, line: UInt = #line) {
        guard case .foundAddress = app.alertState?.item else {
            return XCTFail("the link should offer to pay its address", line: line)
        }
    }

    /// One of each request that changes something different
    struct Requests {
        let labels: URL
        let wallet: URL
        let transfer: URL
        let payment: URL
        let invalidPayment: URL

        var all: [URL] { [labels, wallet, transfer, payment, invalidPayment] }

        @MainActor
        init(directory: URL, testCase: ExternalRequestTestCase) throws {
            let txid = ExternalRequestTestCase.labelledTxid
            let label = ExternalRequestTestCase.labelText
            let labelLines = [
                #"{"type":"tx","ref":"\#(txid)","label":"\#(label)"}"#,
                #"{"type":"output","ref":"\#(txid):0","label":"\#(label)","spendable":false}"#,
            ]

            func write(_ text: String, _ name: String) throws -> URL {
                let url = directory.appendingPathComponent(name)
                try text.write(to: url, atomically: true, encoding: .utf8)
                return url
            }

            labels = try write(labelLines.joined(separator: "\n"), "labels.jsonl")
            wallet = try write(ExternalRequestTestCase.requestedWords, "wallet.txt")
            transfer = try write(ExternalRequestTestCase.receiverRequest, "transfer.txt")
            payment = try testCase.paymentLink()
            invalidPayment = try XCTUnwrap(URL(string: "bitcoin:not-an-address"))
        }
    }

    func paymentLink() throws -> URL {
        try url("bitcoin:\(Self.paymentAddress)?amount=0.00012345")
    }

    func url(_ string: String) throws -> URL {
        try XCTUnwrap(URL(string: string))
    }

    // MARK: - State

    /// Everything an external request can change
    struct Snapshot: Equatable {
        let wallets: Set<WalletId>
        let selectedWallet: WalletId?
        let labels: String
        let backedUpWallets: UInt32?
        let hasPendingBackup: Bool
        let defaultRoute: Route
        let routes: [Route]
        let hasKeyTeleport: Bool
        let sheet: UUID?
        let alertChanges: Int
    }

    func snapshot(_ app: AppManager) async throws -> Snapshot {
        let manager = try XCTUnwrap(app.walletManager, "the test wallet should be open")

        return try await Snapshot(
            wallets: Set(Database().wallets().all().map(\.id)),
            selectedWallet: Database().globalConfig().selectedWallet(),
            labels: manager.labelManager().export(),
            backedUpWallets: CloudBackupManager.shared.rust.backupWalletCount(),
            hasPendingBackup: CloudBackupManager.shared.rust.hasPendingCloudUploadVerification(),
            defaultRoute: app.router.default,
            routes: app.router.routes,
            hasKeyTeleport: app.keyTeleportManager != nil,
            sheet: app.sheetState?.id,
            alertChanges: app.alertChanges
        )
    }

    // MARK: - Setup

    /// Opens a test wallet and sets a PIN, leaving the app unlocked
    func setUpUnlockedWalletApp(words: String = ExternalRequestTestCase.ownWords) async throws -> (AuthManager, AppManager) {
        try await waitForBootstrap()
        let auth = AuthManager.shared
        let app = AppManager.shared

        // the test sets a PIN and deletes its wallets, so never run it over someone's own
        try XCTSkipUnless(auth.type == .none, "an app lock is already set up on this simulator")
        try XCTSkipUnless(!auth.isInDecoyMode(), "the simulator is in decoy mode")
        try XCTSkipUnless(app.selectedNetwork == .bitcoin, "the payment link needs mainnet")
        let existing = try Set(Database().wallets().all().map(\.id))
        try XCTSkipUnless(existing.isEmpty, "wallets already exist on this simulator")

        let savedRoutes = app.router.routes
        addTeardownBlock { @MainActor in
            app.setRoute(savedRoutes)
            app.clearKeyTeleportManager()
            app.alertState = nil
            auth.dispatch(action: .disablePin)
            auth.unlockIfAuthDisabled()
            app.clearWalletManager()

            for wallet in (try? Database().wallets().all()) ?? [] {
                await Self.delete(wallet.id)
            }
        }

        let words = words.split(separator: " ").map(String.init)
        let wallet = try ImportWalletManager().rust.importWallet(enteredWords: [words])
        try app.selectWalletOrThrow(wallet.id)
        _ = try await app.ensureWalletManagerLoaded(id: wallet.id)

        try auth.setPin(Self.pin)
        try await waitUntil("setting the PIN must enable the app lock") { auth.type == .pin }
        auth.lock(reason: .reauthentication)
        let unlock = await auth.handleAndReturnUnlockMode(Self.pin)
        XCTAssertEqual(unlock, .main)

        // selecting the wallet navigates a moment later, which would read as a request's effect
        try await settle()
        return (auth, app)
    }

    /// Shows the handoff in a window of its own, starting in the background
    ///
    /// Returns once it has drawn. A phase set before that would be its first and count as no change, so
    /// whether turning active opens a fresh background lock would depend on the speed of the machine
    func hostedHandoff(_ auth: AuthManager) async throws -> HandoffModel {
        let scene = try XCTUnwrap(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
        let model = HandoffModel()
        let window = UIWindow(windowScene: scene)
        window.rootViewController = UIHostingController(rootView: HandoffRoot(model: model, auth: auth))
        window.isHidden = false
        addTeardownBlock { @MainActor in window.isHidden = true }
        try await waitForUpdate(of: model)
        return model
    }

    /// Waits until SwiftUI has run the tasks of an update that saw the model as it is now
    func waitForUpdate(of model: HandoffModel) async throws {
        try await waitUntil(
            "SwiftUI should update the handoff to \(model.current), last \(String(describing: model.updated))"
        ) { model.updated == model.current }

        // the handoff's task starts in the same update, so let it take its turn too
        try await Task.sleep(for: .milliseconds(50))
    }

    /// Waits until the active app has taken the request, to act on it, keep it for the unlock or drop it
    func waitForDecision(of model: HandoffModel) async throws {
        XCTAssertEqual(model.phase, .active, "only an active app decides")
        try await waitUntil("the active app should decide on the link") {
            if case .arrived = model.stage { false } else { true }
        }

        try await waitForUpdate(of: model)
    }

    func temporaryDirectory() throws -> URL {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: directory) }
        return directory
    }

    /// Deletes a wallet, waiting for the manager the app had open for it to finish closing
    static func delete(_ id: WalletId) async {
        let deadline = Date().addingTimeInterval(15)
        while true {
            do {
                return try await RustWalletManager(id: id).deleteWallet()
            } catch WalletManagerError.WalletLifecycle(_) where Date() < deadline {
                try? await Task.sleep(for: .milliseconds(100))
            } catch {
                return XCTFail("failed to delete a test wallet: \(error)")
            }
        }
    }

    func settle() async throws {
        try await Task.sleep(for: .milliseconds(800))
    }

    func waitUntil(
        _ message: @autoclosure () -> String,
        timeout: TimeInterval = 15,
        file: StaticString = #filePath,
        line: UInt = #line,
        _ condition: () -> Bool
    ) async throws {
        let deadline = Date().addingTimeInterval(timeout)
        while !condition() {
            guard Date() < deadline else {
                XCTFail(message(), file: file, line: line)
                throw CancellationError()
            }

            try await Task.sleep(for: .milliseconds(50))
        }
    }

    func waitForBootstrap() async throws {
        do {
            _ = try await bootstrap()
        } catch AppInitError.AlreadyCalled(_) {}

        // the app and the test can start bootstrap at the same time
        let deadline = Date().addingTimeInterval(15)
        while bootstrapProgress() != .complete {
            guard Date() < deadline else {
                XCTFail("App bootstrap did not complete before the external request test")
                throw CancellationError()
            }

            try await Task.sleep(for: .milliseconds(100))
        }
    }
}

@MainActor
@Observable
final class HandoffModel {
    /// What an update of the handoff depends on
    struct Inputs: Equatable {
        let phase: ScenePhase
        let stage: String
        let lockState: LockState
        let sessionGeneration: UInt64
    }

    var phase = ScenePhase.background
    let inbox = ExternalRequestInbox()

    var stage: ExternalRequestInbox.Stage { inbox.stage }

    /// The inputs of the latest update whose tasks have run
    @ObservationIgnored var updated: Inputs?

    var current: Inputs {
        let auth = AuthManager.shared
        let name = switch stage {
        case .idle: "idle"
        case let .arrived(request): "arrived \(request.id)"
        case let .awaitingUnlock(request): "awaiting \(request.id)"
        case let .confirming(item): "confirming \(item.id)"
        }

        return Inputs(phase: phase, stage: name, lockState: auth.lockState, sessionGeneration: auth.sessionGeneration)
    }

    var isIdle: Bool {
        if case .idle = stage { true } else { false }
    }

    var isAwaitingUnlock: Bool {
        if case .awaitingUnlock = stage { true } else { false }
    }

    var unconfirmed: UnconfirmedImport? {
        if case let .confirming(item) = stage { item.item } else { nil }
    }

    /// Does what the app's onOpenURL does when iOS hands it a link
    func open(_ url: URL) {
        inbox.receive(ExternalRequest(url))
    }
}

/// The amounts Send was opened with, in order
///
/// Looking at the routes later would miss a Send that opened twice, or that closed itself because
/// the test wallet has scanned nothing
@MainActor
final class SendRecorder {
    private(set) var opened: [UInt64?] = []
    private let app: AppManager
    private var last: Route?

    init(_ app: AppManager) {
        self.app = app
        last = app.router.routes.last
        observe()
    }

    func reset() {
        opened = []
    }

    /// What was seen and where the app is now, for a failed wait
    var summary: String {
        "\(opened) with routes \(app.router.routes) and alert \(String(describing: app.alertState?.item))"
    }

    private func observe() {
        withObservationTracking {
            _ = app.router
        } onChange: { [weak self] in
            // this runs before the change lands, so look once it has
            Task { @MainActor in self?.record() }
        }
    }

    private func record() {
        observe()

        let top = app.router.routes.last
        defer { last = top }
        guard top != last, case let .send(.setAmount(id: _, request: request)) = top else { return }

        opened.append(request?.amount()?.asSats())
    }
}

/// The handoff around a view that opens the background lock on return, as the root view does
struct HandoffRoot: View {
    let model: HandoffModel
    let auth: AuthManager

    var body: some View {
        let inputs = model.current

        Color.clear
            .onChange(of: model.phase) { _, phase in
                if phase == .active { auth.releaseBackgroundLockOnForeground() }
            }
            .modifier(ExternalRequestHandoff(inbox: model.inbox, auth: auth))
            .task(id: inputs) { model.updated = inputs }
            .environment(\.scenePhase, model.phase)
    }
}
