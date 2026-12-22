@testable import Cove
import CoveCore
import SwiftUI
import XCTest

/// Links and files handed to Cove act only while the app lock is open
///
/// Runs in the app host against the real auth and app managers and the wallet database. Every
/// wallet is made from published test vectors and deleted afterwards
@MainActor
final class ExternalRequestLockTests: XCTestCase {
    private static let pin = "975310"

    /// BIP39's published test vectors, never used for funds, with the fingerprints their wallets get
    private static let ownWords = "legal winner thank year wave sausage worth useful legal winner thank yellow"
    private static let requestedWords = "letter advice cage absurd amount doctor acoustic avoid letter advice cage above"

    /// A wallet from BIP84's published test vector, and the export a hardware wallet gives for it
    private static let exportedWords = Array(repeating: "abandon", count: 11).joined(separator: " ") + " about"
    private static let hardwareExport =
        "wpkh([73c5da0a/84'/0'/0']xpub6CatWdiZiodmUeTDp8LT5or8nmbKNcuyvz7WyksVFkKB4RHwCD3XyuvPEbvqAQY3rAPshWcMLoP2fMFMKHPJ4ZeZXYVUhLv1VMrjPC7PW6V/<0;1>/*)"

    private static let paymentAddress = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm"

    /// The receiver request from the KeyTeleport documentation
    private static let receiverRequest =
        "https://keyteleport.com/#B$2R0100VHT2AGUUH7KUZUUSTOWOIWHJX3XM7GA2N4BHQOXDFHXLVHVA7K6ZO"

    private static let labelText = "Lunch from a file"
    private static let labelledTxid = String(repeating: "ab", count: 32)

    /// Wallet files, labels with a coin lock, a transfer request and payment links each leave the
    /// app as it was while it is locked and after the PIN opens it, and each works once it is open
    func testRequestsDoNothingBehindTheLockAndWorkOnceItOpens() async throws {
        executionTimeAllowance = 180
        let (auth, app) = try await setUpUnlockedWalletApp()
        let requests = try Requests(directory: temporaryDirectory(), testCase: self)
        let before = try await snapshot(app)

        auth.lock(reason: .background)
        for url in requests.all {
            ScanManager.shared.handleOpenURL(url)
            if url == requests.payment { try await finishLookup(of: url) }
            try await settle()
            let after = try await snapshot(app)
            XCTAssertEqual(after, before, "\(url.lastPathComponent) changed the locked app")
        }

        // the app's own scanner and tag reader share the boundary
        try ScanManager.shared.handleMultiFormat(StringOrData(Self.requestedWords).toMultiFormat())
        try ScanManager.shared.handleNfcScan(NfcMessage.tryNew(string: Self.requestedWords, data: nil))
        _ = ScanManager.shared.handleKeyTeleportText("B$2R not a packet")
        try await settle()
        let afterScans = try await snapshot(app)
        XCTAssertEqual(afterScans, before, "a scan changed the locked app")

        let unlock = await auth.handleAndReturnUnlockMode(Self.pin)
        XCTAssertEqual(unlock, .main)
        try await settle()
        let afterUnlock = try await snapshot(app)
        XCTAssertEqual(afterUnlock, before, "a request made behind the lock acted after the unlock")

        try await assertEveryRequestWorks(requests, app: app, before: before)
    }

    /// The address lookup runs between the request and its alert, so a lock can close in between,
    /// and the alert must not come up in the session that follows
    func testALockDuringTheAddressLookupDropsItsAlert() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let link = try paymentLink()

        // both calls run before the lookup's task can start
        let changes = app.alertChanges
        ScanManager.shared.handleOpenURL(link)
        auth.lock(reason: .reauthentication)
        try await finishLookup(of: link)
        try await settle()
        XCTAssertEqual(app.alertChanges, changes, "the lookup raised its alert behind the lock")

        // a lock that has opened again by the time the lookup ends still ended the session
        let unlock = await auth.handleAndReturnUnlockMode(Self.pin)
        XCTAssertEqual(unlock, .main)
        ScanManager.shared.handleOpenURL(link)
        auth.lock(reason: .background)
        auth.releaseBackgroundLockOnForeground()
        XCTAssertEqual(auth.lockState, .unlocked, "a quick return should open the background lock")
        try await finishLookup(of: link)
        try await settle()
        XCTAssertEqual(app.alertChanges, changes, "the lookup raised its alert in a later session")

        ScanManager.shared.handleOpenURL(link)
        try await waitUntil("the lookup should raise its alert in the session that asked") {
            if case .foundAddress = app.alertState?.item { return true }
            return false
        }
    }

    /// A link can arrive before the app is active again, so it waits for the lock to settle, as a quick
    /// return opens the background lock in the update that makes the app active
    func testALinkWaitsForTheForegroundAndIsHandedOverOnce() async throws {
        executionTimeAllowance = 120
        let (auth, _) = try await setUpUnlockedWalletApp()
        let link = try paymentLink()

        let model = HandoffModel()
        let window = try hostedWindow(HandoffRoot(model: model, auth: auth))
        defer { window.isHidden = true }

        auth.lock(reason: .background)
        model.pendingURL = link
        try await settle()
        XCTAssertEqual(model.handled, [], "the link was handed over in the background")

        model.phase = .active
        try await waitUntil("the link should be handed over in the foreground") { !model.handled.isEmpty }
        XCTAssertEqual(model.handled, [.init(url: link, lockState: .unlocked)])
        XCTAssertNil(model.pendingURL, "the link stayed behind after it was handed over")

        // coming back again repeats nothing, and opening the same link again is a new request
        model.phase = .inactive
        try await settle()
        model.phase = .active
        try await settle()
        XCTAssertEqual(model.handled.count, 1, "the link was handed over twice")

        model.pendingURL = link
        try await waitUntil("the same link should work again") { model.handled.count == 2 }
    }

    /// Face ID opens the lock while its prompt still keeps the app inactive, so a link that waited
    /// behind the lock must be dropped once the app is active, and the next one must work
    func testALinkThatWaitedThroughACredentialUnlockIsDropped() async throws {
        executionTimeAllowance = 120
        let (auth, _) = try await setUpUnlockedWalletApp()
        let link = try paymentLink()

        let model = HandoffModel()
        let window = try hostedWindow(HandoffRoot(model: model, auth: auth))
        defer { window.isHidden = true }

        auth.lock(reason: .background)
        model.phase = .inactive
        model.pendingURL = link
        try await settle()

        // the PIN stands in for Face ID, as both open the lock with a credential
        let unlock = await auth.handleAndReturnUnlockMode(Self.pin)
        XCTAssertEqual(unlock, .main)
        model.phase = .active
        try await settle()
        XCTAssertEqual(model.handled, [], "a link that arrived behind the lock was handed over after it")
        XCTAssertNil(model.pendingURL, "the dropped link stayed behind")

        model.pendingURL = link
        try await waitUntil("a link opened after the unlock should work") { model.handled.count == 1 }
    }

    /// Turning the PIN off must not bring back a session that a lock ended
    func testASessionStaysOverWhenThePinIsTurnedOff() async throws {
        executionTimeAllowance = 120
        let (auth, _) = try await setUpUnlockedWalletApp()

        let session = try XCTUnwrap(UnlockedSession(auth))
        XCTAssertTrue(session.isCurrent)
        auth.lock(reason: .reauthentication)
        let unlock = await auth.handleAndReturnUnlockMode(Self.pin)
        XCTAssertEqual(unlock, .main)
        XCTAssertFalse(session.isCurrent, "the lock should end the session")

        auth.dispatch(action: .disablePin)
        try await waitUntil("turning the PIN off must disable the app lock") { auth.type == .none }
        XCTAssertFalse(session.isCurrent, "turning the PIN off brought back a session the lock ended")

        // with no app lock set up, leaving the app ends no session
        let unprotected = try XCTUnwrap(UnlockedSession(auth))
        auth.lock(reason: .background)
        XCTAssertTrue(unprotected.isCurrent)
    }

    /// Importing a hardware wallet over its loaded watch-only wallet ends in a second step
    func testAHardwareImportReportsItsResult() async throws {
        let (_, app) = try await setUpUnlockedWalletApp(words: Self.exportedWords)
        let changes = try await openHardwareExportOverItsWatchOnlyWallet(app)
        try await waitUntil("the unlocked app should report the import") { app.alertChanges > changes }
    }

    func testALockDuringAHardwareImportDropsItsMessage() async throws {
        let (auth, app) = try await setUpUnlockedWalletApp(words: Self.exportedWords)
        let changes = try await openHardwareExportOverItsWatchOnlyWallet(app)

        // runs before the second step's task can start
        auth.lock(reason: .reauthentication)
        try await settle()
        XCTAssertEqual(app.alertChanges, changes, "the import raised its message behind the lock")
        XCTAssertEqual(try Database().wallets().all().map(\.walletType), [.cold], "the import should still finish")
    }

    // MARK: - Requests

    /// Returns the alert count from just before the import
    private func openHardwareExportOverItsWatchOnlyWallet(_ app: AppManager) async throws -> Int {
        let manager = try XCTUnwrap(app.walletManager, "the test wallet should be open")
        try await manager.setWalletType(.watchOnly)
        try await settle()

        let file = try temporaryDirectory().appendingPathComponent("hardware.txt")
        try Self.hardwareExport.write(to: file, atomically: true, encoding: .utf8)

        let changes = app.alertChanges
        ScanManager.shared.handleOpenURL(file)
        XCTAssertEqual(app.alertChanges, changes, "the import should end in a second step")
        return changes
    }

    /// One of each request that changes something different
    private struct Requests {
        let labels: URL
        let wallet: URL
        let transfer: URL
        let payment: URL
        let invalidPayment: URL

        var all: [URL] { [labels, wallet, transfer, payment, invalidPayment] }

        @MainActor
        init(directory: URL, testCase: ExternalRequestLockTests) throws {
            let txid = ExternalRequestLockTests.labelledTxid
            let label = ExternalRequestLockTests.labelText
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
            wallet = try write(ExternalRequestLockTests.requestedWords, "wallet.txt")
            transfer = try write(ExternalRequestLockTests.receiverRequest, "transfer.txt")
            payment = try testCase.paymentLink()
            invalidPayment = try XCTUnwrap(URL(string: "bitcoin:not-an-address"))
        }
    }

    private func assertEveryRequestWorks(_ requests: Requests, app: AppManager, before: Snapshot) async throws {
        ScanManager.shared.handleOpenURL(requests.labels)
        let labels = try await snapshot(app).labels
        XCTAssertTrue(labels.contains(Self.labelText), "the unlocked app should import the label")
        XCTAssertTrue(labels.contains(#""spendable":false"#), "the unlocked app should import the coin lock")

        ScanManager.shared.handleOpenURL(requests.payment)
        try await waitUntil("the unlocked app should offer to pay the link") {
            if case .foundAddress = app.alertState?.item { return true }
            return false
        }

        ScanManager.shared.handleOpenURL(requests.invalidPayment)
        guard case .invalidPaymentRequest = app.alertState?.item else {
            return XCTFail("the unlocked app should report an invalid link")
        }

        ScanManager.shared.handleOpenURL(requests.transfer)
        XCTAssertEqual(app.router.routes.last?.keyTeleportFlowDirection, .send)

        ScanManager.shared.handleOpenURL(requests.wallet)
        let wallets = try Set(Database().wallets().all().map(\.id))
        let imported = wallets.subtracting(before.wallets)
        XCTAssertEqual(imported.count, 1, "the unlocked app should import the wallet file")
        XCTAssertEqual(Database().globalConfig().selectedWallet(), imported.first)
    }

    private func paymentLink() throws -> URL {
        try XCTUnwrap(URL(string: "bitcoin:\(Self.paymentAddress)?amount=0.00012345"))
    }

    // MARK: - State

    /// Everything an external request can change
    private struct Snapshot: Equatable {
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

    private func snapshot(_ app: AppManager) async throws -> Snapshot {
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
    private func setUpUnlockedWalletApp(words: String = ExternalRequestLockTests.ownWords) async throws -> (AuthManager, AppManager) {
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

    private func hostedWindow(_ root: some View) throws -> UIWindow {
        let scene = try XCTUnwrap(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
        let window = UIWindow(windowScene: scene)
        window.rootViewController = UIHostingController(rootView: root)
        window.isHidden = false
        return window
    }

    private func temporaryDirectory() throws -> URL {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: directory) }
        return directory
    }

    /// Deletes a wallet, waiting for the manager the app had open for it to finish closing
    private static func delete(_ id: WalletId) async {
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

    /// Runs the lookup a payment link starts, so one already started has had the same time to end
    ///
    /// It derives addresses, which can take a debug build longer than any fixed pause
    private func finishLookup(of link: URL) async throws {
        let request = try XCTUnwrap(AddressWithNetwork.paymentRequest(from: link))
        _ = await foundAddressAlert(address: request)
    }

    private func settle() async throws {
        try await Task.sleep(for: .milliseconds(800))
    }

    private func waitUntil(
        _ message: String,
        timeout: TimeInterval = 15,
        file: StaticString = #filePath,
        line: UInt = #line,
        _ condition: () -> Bool
    ) async throws {
        let deadline = Date().addingTimeInterval(timeout)
        while !condition() {
            guard Date() < deadline else {
                XCTFail(message, file: file, line: line)
                throw CancellationError()
            }

            try await Task.sleep(for: .milliseconds(50))
        }
    }

    private func waitForBootstrap() async throws {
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
private final class HandoffModel {
    struct Handled: Equatable {
        let url: URL
        let lockState: LockState
    }

    var phase = ScenePhase.background
    var pendingURL: URL?
    var handled: [Handled] = []
}

/// The handoff around a view that opens the background lock on return, as the root view does
private struct HandoffRoot: View {
    @Bindable var model: HandoffModel
    let auth: AuthManager

    var body: some View {
        Color.clear
            .onChange(of: model.phase) { _, phase in
                if phase == .active { auth.releaseBackgroundLockOnForeground() }
            }
            .modifier(
                ExternalRequestHandoff(pendingURL: $model.pendingURL) { url in
                    model.handled.append(.init(url: url, lockState: auth.lockState))
                }
            )
            .environment(\.scenePhase, model.phase)
    }
}
