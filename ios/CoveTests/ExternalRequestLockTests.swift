@testable import Cove
import CoveCore
import SwiftUI
import XCTest

/// Links, files and scans leave the locked app alone and act in the unlocked session they came in
@MainActor
final class ExternalRequestLockTests: ExternalRequestTestCase {
    /// A wallet from BIP84's published test vector, and the export a hardware wallet gives for it
    private static let exportedWords = Array(repeating: "abandon", count: 11).joined(separator: " ") + " about"
    private static let hardwareExport =
        "wpkh([73c5da0a/84'/0'/0']xpub6CatWdiZiodmUeTDp8LT5or8nmbKNcuyvz7WyksVFkKB4RHwCD3XyuvPEbvqAQY3rAPshWcMLoP2fMFMKHPJ4ZeZXYVUhLv1VMrjPC7PW6V/<0;1>/*)"

    /// Wallet files, labels with a coin lock, a transfer request and payment links each leave the
    /// app as it was while it is locked, and each works at once in the unlocked app
    ///
    /// Leaving the app at the PIN screen ends the wait of the last one, so none acts after the PIN
    func testRequestsDoNothingBehindTheLockAndWorkOnceItOpens() async throws {
        executionTimeAllowance = 180
        let (auth, app) = try await setUpUnlockedWalletApp()
        let requests = try Requests(directory: temporaryDirectory(), testCase: self)
        let model = try await hostedHandoff(auth)
        let before = try await snapshot(app)

        // an app that turns active opens a fresh background lock, so lock it only after that
        model.phase = .active
        try await waitForUpdate(of: model)
        auth.lock(reason: .background)
        for url in requests.all {
            let work = ScanManager.shared.startedWork
            model.open(url)
            try await waitForDecision(of: model)
            XCTAssertEqual(auth.lockState, .locked, "\(url.lastPathComponent) needs a locked app to wait")
            XCTAssertTrue(model.isAwaitingUnlock, "\(url.lastPathComponent) should wait for the unlock")
            XCTAssertEqual(ScanManager.shared.startedWork, work, "\(url.lastPathComponent) started work behind the lock")
            let after = try await snapshot(app)
            XCTAssertEqual(after, before, "\(url.lastPathComponent) changed the locked app")
        }

        // the app's own scanner and tag reader share the boundary, and nothing keeps what they read
        try Scans(
            tag: NfcMessage.tryNew(string: Self.requestedWords, data: nil),
            code: StringOrData(Self.requestedWords).toMultiFormat()
        ).handOver()
        _ = ScanManager.shared.handleKeyTeleportText("B$2R not a packet")
        let afterScans = try await snapshot(app)
        XCTAssertEqual(afterScans, before, "a scan changed the locked app")

        auth.lock(reason: .background)
        let unlock = await auth.handleAndReturnUnlockMode(Self.pin)
        XCTAssertEqual(unlock, .main)
        try await settle()
        XCTAssertTrue(model.isIdle, "leaving the app should end the wait")
        let afterUnlock = try await snapshot(app)
        XCTAssertEqual(afterUnlock, before, "a request acted after its wait ended")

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
        let model = try await hostedHandoff(auth)

        let earlier = ScanManager.shared.startedWork
        auth.lock(reason: .background)
        model.open(link)
        try await waitForUpdate(of: model)
        XCTAssertEqual(ScanManager.shared.startedWork, earlier, "the link was handed over in the background")

        model.phase = .active
        try await waitForDecision(of: model)
        let first = ScanManager.shared.startedWork
        XCTAssertNotEqual(first, earlier, "the link should be handed over in the foreground")
        await first?.value
        assertOffersToPay(app)

        // coming back again repeats nothing, and opening the same link again is a new request
        model.phase = .inactive
        try await waitForUpdate(of: model)
        model.phase = .active
        try await waitForUpdate(of: model)
        XCTAssertEqual(ScanManager.shared.startedWork, first, "the link was handed over twice")

        model.open(link)
        try await waitForDecision(of: model)
        XCTAssertNotEqual(ScanManager.shared.startedWork, first, "the same link should work again")
    }

    /// iOS can deliver a link and Face ID can open the lock before SwiftUI updates once, so only the
    /// order in which they came can tell a link made behind the lock from one made after it
    func testTheOrderOfALinkAndAnUnlockDecidesWithinOneUpdate() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let link = try paymentLink()
        let model = try await hostedHandoff(auth)
        let sends = SendRecorder(app)

        auth.lock(reason: .background)
        model.phase = .inactive
        try await waitForUpdate(of: model)

        // nothing suspends between these, so SwiftUI first sees the link with the lock open
        model.open(link)
        unlockWithFaceID(auth)
        model.phase = .active
        try await waitUntil("a link that arrived before the unlock should open Send") { sends.opened == [Self.paymentSats] }
        try await settle()
        app.alertState = nil

        // a lock and an unlock after the link end its wait, even within one update
        sends.reset()
        auth.lock(reason: .background)
        model.phase = .inactive
        try await waitForUpdate(of: model)

        model.open(link)
        auth.lock(reason: .background)
        unlockWithFaceID(auth)
        model.phase = .active
        try await waitForDecision(of: model)
        await ScanManager.shared.startedWork?.value
        XCTAssertEqual(sends.opened, [], "a link from before the last lock opened Send")
        XCTAssertNil(app.alertState, "a link from before the last lock raised an alert")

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
        XCTAssertEqual(auth.lockState, .unlocked, "a quick return should open the background lock")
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

        let beforeAQuickReturn = Scans(tag: tag, code: code)
        auth.lock(reason: .background)
        auth.releaseBackgroundLockOnForeground()
        XCTAssertEqual(auth.lockState, .unlocked, "a quick return should open the background lock")
        try beforeAQuickReturn.handOver()
        let afterAQuickReturn = try await snapshot(app)
        XCTAssertEqual(afterAQuickReturn, before, "a scan made before the lock acted after a quick return")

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

    // MARK: - Steps

    /// Turns the PIN off as Settings does, which checks the PIN without unlocking anything
    private func turnPinOffFromSettings(_ auth: AuthManager, afterCheck: () -> Void = {}) async throws {
        XCTAssertTrue(auth.checkPin(Self.pin))
        afterCheck()
        auth.dispatch(action: .disablePin)
        try await waitUntil("turning the PIN off must disable the app lock") { auth.type == .none }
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

    private func assertEveryRequestWorks(
        _ requests: Requests, app: AppManager, before: Snapshot
    ) async throws {
        try openUnlocked(requests.labels)
        let labels = try await snapshot(app).labels
        XCTAssertTrue(labels.contains(Self.labelText), "the unlocked app should import the label")
        XCTAssertTrue(labels.contains(#""spendable":false"#), "the unlocked app should import the coin lock")

        try await openStartingWork(requests.payment).value
        assertOffersToPay(app)

        try openUnlocked(requests.invalidPayment)
        guard case .invalidPaymentRequest = app.alertState?.item else {
            return XCTFail("the unlocked app should report an invalid link")
        }

        try openUnlocked(requests.transfer)
        XCTAssertEqual(app.router.routes.last?.keyTeleportFlowDirection, .send)

        try openUnlocked(requests.wallet)
        let wallets = try Set(Database().wallets().all().map(\.id))
        let imported = wallets.subtracting(before.wallets)
        XCTAssertEqual(imported.count, 1, "the unlocked app should import the wallet file")
        XCTAssertEqual(Database().globalConfig().selectedWallet(), imported.first)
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
}
