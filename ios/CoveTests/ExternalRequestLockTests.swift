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
            let work = ScanManager.shared.startedWork
            ScanManager.shared.handleOpenURL(ExternalRequest(url))
            XCTAssertEqual(ScanManager.shared.startedWork, work, "\(url.lastPathComponent) started work behind the lock")
            await ScanManager.shared.startedWork?.value
            let after = try await snapshot(app)
            XCTAssertEqual(after, before, "\(url.lastPathComponent) changed the locked app")
        }

        // the app's own scanner and tag reader share the boundary
        try Scans(
            tag: NfcMessage.tryNew(string: Self.requestedWords, data: nil),
            code: StringOrData(Self.requestedWords).toMultiFormat()
        ).handOver()
        _ = ScanManager.shared.handleKeyTeleportText("B$2R not a packet")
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
    /// and the alert must not come up behind it or in the session that follows
    ///
    /// Each lookup starts with the request but can't run before the test awaits it, so the lock
    /// always comes first and the lookup's own end decides when to look
    func testALockDuringTheAddressLookupDropsItsAlert() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let link = try paymentLink()
        let changes = app.alertChanges

        let endsBehindTheLock = try openStartingWork(link)
        auth.lock(reason: .reauthentication)
        await endsBehindTheLock.value
        XCTAssertEqual(auth.lockState, .locked)
        XCTAssertEqual(app.alertChanges, changes, "the lookup raised its alert behind the lock")
        unlockWithFaceID(auth)

        let endsAfterACredential = try openStartingWork(link)
        auth.lock(reason: .reauthentication)
        unlockWithFaceID(auth)
        await endsAfterACredential.value
        XCTAssertEqual(app.alertChanges, changes, "the lookup raised its alert after a later unlock")

        let endsAfterAQuickReturn = try openStartingWork(link)
        auth.lock(reason: .background)
        auth.releaseBackgroundLockOnForeground()
        XCTAssertEqual(auth.lockState, .unlocked, "a quick return should open the background lock")
        await endsAfterAQuickReturn.value
        XCTAssertEqual(app.alertChanges, changes, "the lookup raised its alert after a quick return")

        try await openStartingWork(link).value
        assertOffersToPay(app)
    }

    /// A link can arrive before the app is active again, so it waits for the lock to settle, as a quick
    /// return opens the background lock in the update that makes the app active
    func testALinkWaitsForTheForegroundAndIsHandedOverOnce() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let link = try paymentLink()
        let model = try hostedHandoff(auth)

        auth.lock(reason: .background)
        model.open(link)
        try await waitForUpdate(of: model)
        XCTAssertEqual(model.handedOver, [], "the link was handed over in the background")

        model.phase = .active
        try await waitForDecision(of: model)
        XCTAssertEqual(model.handedOver, [.unlocked])
        await ScanManager.shared.startedWork?.value
        assertOffersToPay(app)

        // coming back again repeats nothing, and opening the same link again is a new request
        model.phase = .inactive
        try await waitForUpdate(of: model)
        model.phase = .active
        try await waitForUpdate(of: model)
        XCTAssertEqual(model.handedOver.count, 1, "the link was handed over twice")

        model.open(link)
        try await waitForDecision(of: model)
        XCTAssertEqual(model.handedOver.count, 2, "the same link should work again")
    }

    /// Face ID opens the lock while its prompt still keeps the app inactive, so a link that waited
    /// behind the lock must be dropped once the app is active, and the next one must work
    func testALinkThatWaitedThroughACredentialUnlockIsDropped() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let link = try paymentLink()
        let model = try hostedHandoff(auth)
        let changes = app.alertChanges

        auth.lock(reason: .background)
        model.phase = .inactive
        model.open(link)
        try await waitForUpdate(of: model)

        unlockWithFaceID(auth)
        model.phase = .active
        try await waitForDecision(of: model)
        await ScanManager.shared.startedWork?.value
        XCTAssertEqual(app.alertChanges, changes, "a link that arrived behind the lock acted after it")

        model.open(link)
        try await waitForDecision(of: model)
        await ScanManager.shared.startedWork?.value
        assertOffersToPay(app)
    }

    /// iOS can deliver a link and Face ID can open the lock before SwiftUI updates once, so only the
    /// order in which they came can tell a link made behind the lock from one made after it
    func testTheOrderOfALinkAndAnUnlockDecidesWithinOneUpdate() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let link = try paymentLink()
        let model = try hostedHandoff(auth)
        let changes = app.alertChanges

        auth.lock(reason: .background)
        model.phase = .inactive
        try await waitForUpdate(of: model)

        // nothing suspends between these, so SwiftUI first sees the link with the lock open
        model.open(link)
        unlockWithFaceID(auth)
        model.phase = .active
        try await waitForDecision(of: model)
        await ScanManager.shared.startedWork?.value
        XCTAssertEqual(app.alertChanges, changes, "a link that arrived before the unlock acted after it")

        auth.lock(reason: .background)
        model.phase = .inactive
        try await waitForUpdate(of: model)

        unlockWithFaceID(auth)
        model.open(link)
        model.phase = .active
        try await waitForDecision(of: model)
        await ScanManager.shared.startedWork?.value
        assertOffersToPay(app)

        // a quick return asks for no credential, so a link that comes with it acts
        app.alertState = nil
        auth.lock(reason: .background)
        model.phase = .background
        try await waitForUpdate(of: model)

        model.open(link)
        model.phase = .active
        try await waitForDecision(of: model)
        XCTAssertEqual(model.handedOver.last, .unlocked, "a quick return should open the background lock")
        await ScanManager.shared.startedWork?.value
        assertOffersToPay(app)
    }

    /// SwiftUI also hands over tags and QR codes after their readers report them, so the same order
    /// decides for them
    func testTheOrderOfAScanAndAnUnlockDecides() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let tag = try NfcMessage.tryNew(string: Self.requestedWords, data: nil)
        let code = try StringOrData(Self.receiverRequest).toMultiFormat()
        let before = try await snapshot(app)

        let early = Scans(tag: tag, code: code)
        auth.lock(reason: .background)
        unlockWithFaceID(auth)
        try early.handOver()
        let after = try await snapshot(app)
        XCTAssertEqual(after, before, "a scan made before the lock acted after the unlock")

        try Scans(tag: tag, code: code).handOver()
        XCTAssertEqual(app.router.routes.last?.keyTeleportFlowDirection, .send, "the QR code should work")
        let wallets = try Set(Database().wallets().all().map(\.id))
        XCTAssertEqual(wallets.subtracting(before.wallets).count, 1, "the tag should import its wallet")
    }

    /// A session ends for good when the app locks, whichever way the lock opens and even if the PIN
    /// is then turned off
    func testASessionThatEndedNeverComesBack() async throws {
        executionTimeAllowance = 120
        let (auth, _) = try await setUpUnlockedWalletApp()

        let endedByReauthentication = try startSession(auth)
        auth.lock(reason: .reauthentication)
        XCTAssertFalse(endedByReauthentication.isCurrent, "the lock should end the session")
        let unlock = await auth.handleAndReturnUnlockMode(Self.pin)
        XCTAssertEqual(unlock, .main)
        XCTAssertFalse(endedByReauthentication.isCurrent, "the PIN brought the session back")

        let endedInTheBackground = try startSession(auth)
        let credentials = auth.credentialUnlockGeneration
        auth.lock(reason: .background)
        XCTAssertFalse(endedInTheBackground.isCurrent, "the background lock should end the session")
        auth.releaseBackgroundLockOnForeground()
        XCTAssertEqual(auth.lockState, .unlocked, "a quick return should open the background lock")
        XCTAssertFalse(endedInTheBackground.isCurrent, "the quick return brought the session back")

        try await turnPinOffFromSettings(auth) {
            XCTAssertFalse(endedInTheBackground.isCurrent, "checking the PIN in Settings brought the session back")
        }
        XCTAssertEqual(auth.credentialUnlockGeneration, credentials, "Settings should not count as an unlock")
        XCTAssertFalse(endedByReauthentication.isCurrent, "turning the PIN off brought back the first session")
        XCTAssertFalse(endedInTheBackground.isCurrent, "turning the PIN off brought back the second session")
    }

    /// With no app lock set up, leaving the app ends no session, but a lock set up later does
    func testASessionStartedWithoutAnAppLockEndsAtTheFirstRealLock() async throws {
        executionTimeAllowance = 120
        let (auth, _) = try await setUpUnlockedWalletApp()
        try await turnPinOffFromSettings(auth)

        let session = try startSession(auth)
        auth.lock(reason: .background)
        XCTAssertEqual(auth.lockState, .unlocked, "nothing should lock without an app lock")
        XCTAssertTrue(session.isCurrent, "leaving the app without an app lock ended the session")
        auth.releaseBackgroundLockOnForeground()
        XCTAssertTrue(session.isCurrent, "coming back without an app lock ended the session")

        try auth.setPin(Self.pin)
        try await waitUntil("setting the PIN must enable the app lock") { auth.type == .pin }
        XCTAssertTrue(session.isCurrent, "setting a PIN locks nothing, so the session should go on")

        auth.lock(reason: .background)
        auth.releaseBackgroundLockOnForeground()
        XCTAssertEqual(auth.lockState, .unlocked, "a quick return should open the background lock")
        XCTAssertFalse(session.isCurrent, "the first real lock should end the session")

        try await turnPinOffFromSettings(auth)
        XCTAssertFalse(session.isCurrent, "turning the PIN off brought the session back")
    }

    /// Importing a hardware wallet over its loaded watch-only wallet ends in a second step
    func testAHardwareImportReportsItsResult() async throws {
        let (_, app) = try await setUpUnlockedWalletApp(words: Self.exportedWords)
        let export = try await hardwareExportOfItsWatchOnlyWallet(app)
        let changes = app.alertChanges

        let secondStep = try openStartingWork(export)
        XCTAssertEqual(app.alertChanges, changes, "the import should end in a second step")
        await secondStep.value
        XCTAssertGreaterThan(app.alertChanges, changes, "the unlocked app should report the import")
    }

    func testALockDuringAHardwareImportDropsItsMessage() async throws {
        let (auth, app) = try await setUpUnlockedWalletApp(words: Self.exportedWords)
        let export = try await hardwareExportOfItsWatchOnlyWallet(app)
        let changes = app.alertChanges

        let secondStep = try openStartingWork(export)
        auth.lock(reason: .reauthentication)
        await secondStep.value
        XCTAssertEqual(app.alertChanges, changes, "the import raised its message behind the lock")
        XCTAssertEqual(try Database().wallets().all().map(\.walletType), [.cold], "the import should still finish")
    }

    // MARK: - Requests

    /// Opens a link or file and returns the work it leaves running, which hasn't begun yet
    private func openStartingWork(_ url: URL) throws -> Task<Void, Never> {
        let earlier = ScanManager.shared.startedWork
        ScanManager.shared.handleOpenURL(ExternalRequest(url))
        let work = try XCTUnwrap(ScanManager.shared.startedWork)
        XCTAssertNotEqual(work, earlier, "\(url.lastPathComponent) should leave work running")
        return work
    }

    private func startSession(_ auth: AuthManager) throws -> UnlockedSession {
        let session = try XCTUnwrap(UnlockedSession(auth, arrival: .now))
        XCTAssertTrue(session.isCurrent)
        return session
    }

    /// Turns the PIN off as Settings does, which checks the PIN without unlocking anything
    private func turnPinOffFromSettings(_ auth: AuthManager, afterCheck: () -> Void = {}) async throws {
        XCTAssertTrue(auth.checkPin(Self.pin))
        afterCheck()
        auth.dispatch(action: .disablePin)
        try await waitUntil("turning the PIN off must disable the app lock") { auth.type == .none }
    }

    /// Opens the lock the way the lock screen does once Face ID succeeds, without its system prompt
    private func unlockWithFaceID(_ auth: AuthManager) {
        XCTAssertEqual(auth.lockState, .locked, "there should be a lock to open")
        auth.appLockState.wrappedValue = .unlocked
        XCTAssertEqual(auth.lockState, .unlocked)
    }

    private func assertOffersToPay(_ app: AppManager, line: UInt = #line) {
        guard case .foundAddress = app.alertState?.item else {
            return XCTFail("the link should offer to pay its address", line: line)
        }
    }

    /// Makes the open wallet watch-only and returns the file that completes it
    private func hardwareExportOfItsWatchOnlyWallet(_ app: AppManager) async throws -> URL {
        let manager = try XCTUnwrap(app.walletManager, "the test wallet should be open")
        try await manager.setWalletType(.watchOnly)
        try await waitUntil("the open wallet should become watch-only") {
            manager.walletMetadata.walletType == .watchOnly
        }

        let file = try temporaryDirectory().appendingPathComponent("hardware.txt")
        try Self.hardwareExport.write(to: file, atomically: true, encoding: .utf8)
        return file
    }

    /// A tag and a QR code as their readers report them, before SwiftUI hands them over
    @MainActor
    private struct Scans {
        private let reader = NFCReader()
        private let code: ExternalRequest<MultiFormat>

        init(tag: NfcMessage, code: MultiFormat) {
            reader.receive(tag)
            self.code = ExternalRequest(code)
        }

        func handOver() throws {
            ScanManager.shared.handleMultiFormat(code)
            try ScanManager.shared.handleNfcScan(XCTUnwrap(reader.scannedTag))
        }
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
        ScanManager.shared.handleOpenURL(ExternalRequest(requests.labels))
        let labels = try await snapshot(app).labels
        XCTAssertTrue(labels.contains(Self.labelText), "the unlocked app should import the label")
        XCTAssertTrue(labels.contains(#""spendable":false"#), "the unlocked app should import the coin lock")

        try await openStartingWork(requests.payment).value
        assertOffersToPay(app)

        ScanManager.shared.handleOpenURL(ExternalRequest(requests.invalidPayment))
        guard case .invalidPaymentRequest = app.alertState?.item else {
            return XCTFail("the unlocked app should report an invalid link")
        }

        ScanManager.shared.handleOpenURL(ExternalRequest(requests.transfer))
        XCTAssertEqual(app.router.routes.last?.keyTeleportFlowDirection, .send)

        ScanManager.shared.handleOpenURL(ExternalRequest(requests.wallet))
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

    /// Shows the handoff in a window of its own, starting in the background
    private func hostedHandoff(_ auth: AuthManager) throws -> HandoffModel {
        let scene = try XCTUnwrap(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
        let model = HandoffModel()
        let window = UIWindow(windowScene: scene)
        window.rootViewController = UIHostingController(rootView: HandoffRoot(model: model, auth: auth))
        window.isHidden = false
        addTeardownBlock { @MainActor in window.isHidden = true }
        return model
    }

    /// Waits until SwiftUI has run the tasks of an update that saw the model as it is now
    private func waitForUpdate(of model: HandoffModel) async throws {
        try await waitUntil("SwiftUI should update the handoff") { model.updated == model.current }

        // the handoff's task starts in the same update, so let it take its turn too
        try await Task.sleep(for: .milliseconds(50))
    }

    /// Waits until the active app has taken the request, to act on it or to drop it
    private func waitForDecision(of model: HandoffModel) async throws {
        XCTAssertEqual(model.phase, .active, "only an active app decides")
        try await waitUntil("the active app should decide on the link") { model.pending == nil }
        try await waitForUpdate(of: model)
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
    /// What an update of the handoff depends on
    struct Inputs: Equatable {
        let phase: ScenePhase
        let pending: ExternalRequest<URL>?
    }

    var phase = ScenePhase.background
    var pending: ExternalRequest<URL>?

    /// The lock state each time a request was handed over
    @ObservationIgnored var handedOver: [LockState] = []

    /// The inputs of the latest update whose tasks have run
    @ObservationIgnored var updated: Inputs?

    var current: Inputs { Inputs(phase: phase, pending: pending) }

    /// Does what the app's onOpenURL does when iOS hands it a link
    func open(_ url: URL) {
        pending = ExternalRequest(url)
    }
}

/// The handoff around a view that opens the background lock on return, as the root view does
private struct HandoffRoot: View {
    @Bindable var model: HandoffModel
    let auth: AuthManager

    var body: some View {
        let inputs = model.current

        Color.clear
            .onChange(of: model.phase) { _, phase in
                if phase == .active { auth.releaseBackgroundLockOnForeground() }
            }
            .modifier(
                ExternalRequestHandoff(pending: $model.pending) { request in
                    model.handedOver.append(auth.lockState)
                    ScanManager.shared.handleOpenURL(request)
                }
            )
            .task(id: inputs) { model.updated = inputs }
            .environment(\.scenePhase, model.phase)
    }
}
