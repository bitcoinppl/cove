@testable import Cove
import CoveCore
import SwiftUI
import XCTest

/// Links and files handed to Cove act only while the app lock is open, and one that waited for the
/// unlock acts once, in the session it was opened for
///
/// Runs in the app host against the real auth and app managers and the wallet database. Every
/// wallet is made from published test vectors and deleted afterwards
@MainActor
final class ExternalRequestLockTests: XCTestCase {
    private static let pin = "975310"
    private static let decoyPin = "864208"

    /// BIP39's published test vectors, never used for funds, with the fingerprints their wallets get
    private static let ownWords = "legal winner thank year wave sausage worth useful legal winner thank yellow"
    private static let requestedWords = "letter advice cage absurd amount doctor acoustic avoid letter advice cage above"

    /// A wallet from BIP84's published test vector, and the export a hardware wallet gives for it
    private static let exportedWords = Array(repeating: "abandon", count: 11).joined(separator: " ") + " about"
    private static let hardwareExport =
        "wpkh([73c5da0a/84'/0'/0']xpub6CatWdiZiodmUeTDp8LT5or8nmbKNcuyvz7WyksVFkKB4RHwCD3XyuvPEbvqAQY3rAPshWcMLoP2fMFMKHPJ4ZeZXYVUhLv1VMrjPC7PW6V/<0;1>/*)"

    private static let paymentAddress = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm"
    private static let paymentSats: UInt64 = 12345

    /// The receiver request from the KeyTeleport documentation
    private static let receiverRequest =
        "https://keyteleport.com/#B$2R0100VHT2AGUUH7KUZUUSTOWOIWHJX3XM7GA2N4BHQOXDFHXLVHVA7K6ZO"

    private static let labelText = "Lunch from a file"
    private static let labelledTxid = String(repeating: "ab", count: 32)

    /// Wallet files, labels with a coin lock, a transfer request and payment links each leave the
    /// app as it was while it is locked, and each works at once in the unlocked app
    ///
    /// Leaving the app at the PIN screen ends the wait of the last one, so none acts after the PIN
    func testRequestsDoNothingBehindTheLockAndWorkOnceItOpens() async throws {
        executionTimeAllowance = 180
        let (auth, app) = try await setUpUnlockedWalletApp()
        let requests = try Requests(directory: temporaryDirectory(), testCase: self)
        let model = try hostedHandoff(auth)
        let before = try await snapshot(app)

        auth.lock(reason: .background)
        model.phase = .active
        for url in requests.all {
            let work = ScanManager.shared.startedWork
            model.open(url)
            try await waitForDecision(of: model)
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

    /// A payment link opens Send with its amount after the PIN, asks nothing, and never comes back
    func testAPaymentLinkOpensSendOnceAfterTheUnlock() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let model = try hostedHandoff(auth)
        let sends = SendRecorder(app)

        auth.lock(reason: .background)
        model.phase = .active
        try model.open(paymentLink())
        try await waitForDecision(of: model)
        XCTAssertTrue(model.isAwaitingUnlock)

        let wrongPin = await auth.handleAndReturnUnlockMode("111111")
        XCTAssertEqual(wrongPin, .locked)
        try await waitForUpdate(of: model)
        XCTAssertTrue(model.isAwaitingUnlock, "a wrong PIN should leave the link waiting")
        XCTAssertEqual(sends.opened, [], "Send opened behind the lock")

        let unlock = await auth.handleAndReturnUnlockMode(Self.pin)
        XCTAssertEqual(unlock, .main)
        try await waitUntil("the link should open Send after the PIN") { sends.opened == [Self.paymentSats] }
        XCTAssertTrue(model.isIdle, "the link should be used up")

        auth.lock(reason: .reauthentication)
        try await waitForUpdate(of: model)
        unlockWithFaceID(auth)
        try await settle()
        XCTAssertEqual(sends.opened, [Self.paymentSats], "the link opened Send again")
    }

    /// Everything that ends a wait drops the link for good, even though a credential then opens the app
    func testAWaitThatEndedOpensNothing() async throws {
        executionTimeAllowance = 180
        let (auth, app) = try await setUpUnlockedWalletApp()
        try auth.rust.setDecoyPin(pin: Self.decoyPin)
        addTeardownBlock { @MainActor in
            if auth.isInDecoyMode() { auth.switchToMainMode() }
            auth.dispatch(action: .disableDecoyPin)
        }

        let model = try hostedHandoff(auth)
        let sends = SendRecorder(app)
        model.phase = .active

        func assertDropped(_ name: String, unlock: () async -> Void) async throws {
            auth.lock(reason: .background)
            try model.open(paymentLink())
            try await waitForDecision(of: model)
            XCTAssertTrue(model.isAwaitingUnlock, name)

            await unlock()
            XCTAssertEqual(auth.lockState, .unlocked, name)
            try await waitUntil("\(name) should drop the link") { model.isIdle }
            await ScanManager.shared.startedWork?.value
            try await settle()
            XCTAssertEqual(sends.opened, [], "a link opened Send after \(name)")
            XCTAssertNil(app.alertState, "a link showed an alert after \(name)")
        }

        try await assertDropped("a second lock") {
            auth.lock(reason: .background)
            _ = await auth.handleAndReturnUnlockMode(Self.pin)
        }

        try await assertDropped("a cancelled unlock") {
            auth.cancelUnlock()
            _ = await auth.handleAndReturnUnlockMode(Self.pin)
        }

        // no wipe has this id, so it fails and erases nothing
        try await assertDropped("a wipe") {
            await auth.retryWipe(ShutdownAttemptId(value: "no such wipe"))
            XCTAssertNotEqual(auth.wipePresentationState, .idle, "the wipe should fail")
            auth.clearWipeFailure()
            _ = await auth.handleAndReturnUnlockMode(Self.pin)
        }

        try await assertDropped("a switch to decoy mode") {
            let unlock = await auth.handleAndReturnUnlockMode(Self.decoyPin)
            XCTAssertEqual(unlock, .decoy)
        }

        try await assertDropped("a switch to main mode") {
            let unlock = await auth.handleAndReturnUnlockMode(Self.pin)
            XCTAssertEqual(unlock, .main)
        }
    }

    /// A resumed payment gets the same checks as any other, so a problem shows instead of Send
    func testAResumedPaymentKeepsItsChecks() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let sends = SendRecorder(app)
        let own = try await XCTUnwrap(app.walletManager).firstAddress().addressUnformatted()

        try await resume(url("bitcoin:tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx?amount=0.001"), auth: auth)
        guard case .addressWrongNetwork = app.alertState?.item else { return XCTFail("the network check is gone") }

        try await resume(url("bitcoin:not-an-address"), auth: auth)
        guard case .invalidPaymentRequest = app.alertState?.item else { return XCTFail("the link check is gone") }

        try await resume(url("bitcoin:\(own)?amount=0.001"), auth: auth)
        guard case .foundAddress(request: _, owner: .some) = app.alertState?.item else {
            return XCTFail("the user should hear that the address is their own")
        }

        XCTAssertEqual(sends.opened, [], "Send opened past a check")
    }

    /// The lookup before Send can outlast the session the unlock opened
    func testALockDuringAResumedLookupOpensNothing() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let sends = SendRecorder(app)
        let changes = app.alertChanges

        let work = try startResuming(paymentLink(), auth: auth)
        auth.lock(reason: .reauthentication)
        unlockWithFaceID(auth)
        await work.value
        try await settle()
        XCTAssertEqual(sends.opened, [], "a lookup from an ended session opened Send")
        XCTAssertEqual(app.alertChanges, changes, "a lookup from an ended session raised an alert")
    }

    /// Imports and transfers ask first after the unlock, and only a yes in that session acts
    func testImportsWaitForConfirmationAfterTheUnlock() async throws {
        executionTimeAllowance = 180
        let (auth, app) = try await setUpUnlockedWalletApp()
        let requests = try Requests(directory: temporaryDirectory(), testCase: self)
        let model = try hostedHandoff(auth)
        let before = try await snapshot(app)
        model.phase = .active

        let transferLink = try url(Self.receiverRequest)
        let expected: [(URL, UnconfirmedImport.Kind)] = [
            (requests.labels, .labels), (requests.wallet, .wallet),
            (requests.transfer, .keyTeleport), (transferLink, .keyTeleport),
        ]

        for (url, kind) in expected {
            let name = url.lastPathComponent
            let item = try await unlockToConfirm(url, model: model, auth: auth)
            XCTAssertEqual(item.kind, kind, name)
            let asked = try await snapshot(app)
            XCTAssertEqual(asked, before, "\(name) acted before it was confirmed")

            // the question goes with its session, and a yes that comes after that does nothing
            auth.lock(reason: .background)
            try await waitUntil("another lock should drop the question for \(name)") { model.isIdle }
            ScanManager.shared.confirm(item)
            unlockWithFaceID(auth)
            ScanManager.shared.confirm(item)
            let after = try await snapshot(app)
            XCTAssertEqual(after, before, "\(name) acted after its session ended")
        }

        // an address in a file is no payment link, so it doesn't wait
        let address = try temporaryDirectory().appendingPathComponent("address.txt")
        try Self.paymentAddress.write(to: address, atomically: true, encoding: .utf8)
        auth.lock(reason: .background)
        model.open(address)
        try await waitForDecision(of: model)
        unlockWithFaceID(auth)
        try await waitUntil("a file with an address should be dropped") { model.isIdle }
        await ScanManager.shared.startedWork?.value
        let afterAddress = try await snapshot(app)
        XCTAssertEqual(afterAddress, before, "a file with an address acted after the unlock")

        try await ScanManager.shared.confirm(unlockToConfirm(requests.labels, model: model, auth: auth))
        let labels = try await snapshot(app).labels
        XCTAssertTrue(labels.contains(Self.labelText), "confirming should import the label")

        try await ScanManager.shared.confirm(unlockToConfirm(transferLink, model: model, auth: auth))
        XCTAssertEqual(app.router.routes.last?.keyTeleportFlowDirection, .send, "confirming should start the transfer")

        try await ScanManager.shared.confirm(unlockToConfirm(requests.wallet, model: model, auth: auth))
        let wallets = try Set(Database().wallets().all().map(\.id))
        XCTAssertEqual(wallets.subtracting(before.wallets).count, 1, "confirming should import the wallet")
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

    /// Face ID opens the lock while its prompt still keeps the app inactive, so a link that waited
    /// behind the lock must open Send once the app is active, and the next one must ask
    func testALinkThatWaitedThroughFaceIDResumesInTheForeground() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let link = try paymentLink()
        let model = try hostedHandoff(auth)
        let sends = SendRecorder(app)

        // the prompt can come before or after the app is first active with the link
        for isActiveFirst in [false, true] {
            sends.reset()
            auth.lock(reason: .background)
            model.phase = isActiveFirst ? .active : .inactive
            model.open(link)
            try await waitForUpdate(of: model)
            model.phase = .inactive
            try await waitForUpdate(of: model)

            unlockWithFaceID(auth)
            try await waitForUpdate(of: model)
            XCTAssertEqual(sends.opened, [], "the link acted before the app was active")

            model.phase = .active
            try await waitUntil("the link should open Send once the app is active") { sends.opened == [Self.paymentSats] }
            try await settle()
            XCTAssertEqual(sends.opened, [Self.paymentSats], "the link opened Send twice")
        }

        app.alertState = nil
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
        try openUnlocked(url)
        let work = try XCTUnwrap(ScanManager.shared.startedWork)
        XCTAssertNotEqual(work, earlier, "\(url.lastPathComponent) should leave work running")
        return work
    }

    /// Opens a link or file in the unlocked app
    private func openUnlocked(_ url: URL) throws {
        try ScanManager.shared.handleOpenURL(url, in: startSession(AuthManager.shared))
    }

    /// Takes a link through the lock and leaves its address lookup running
    private func startResuming(_ url: URL, auth: AuthManager) throws -> Task<Void, Never> {
        let earlier = ScanManager.shared.startedWork
        try beginResuming(url, auth: auth)
        let work = try XCTUnwrap(ScanManager.shared.startedWork)
        XCTAssertNotEqual(work, earlier, "\(url) should leave work running")
        return work
    }

    private func resume(_ url: URL, auth: AuthManager) async throws {
        AppManager.shared.alertState = nil
        try beginResuming(url, auth: auth)
        await ScanManager.shared.startedWork?.value
    }

    private func beginResuming(_ url: URL, auth: AuthManager) throws {
        auth.lock(reason: .background)
        let request = ExternalRequest(url)
        unlockWithFaceID(auth)

        guard case let .resumed(session) = RequestAdmission(auth, arrival: request.arrival) else {
            return XCTFail("\(url) should resume after the unlock")
        }

        XCTAssertNil(ScanManager.shared.resumeOpenURL(url, in: session), "a payment asks nothing of its own")
    }

    /// Opens an import behind the lock and returns the question the unlock raises
    private func unlockToConfirm(_ url: URL, model: HandoffModel, auth: AuthManager) async throws -> UnconfirmedImport {
        auth.lock(reason: .background)
        model.open(url)
        try await waitForDecision(of: model)
        XCTAssertTrue(model.isAwaitingUnlock, "\(url.lastPathComponent) should wait for the unlock")

        unlockWithFaceID(auth)
        try await waitUntil("\(url.lastPathComponent) should ask after the unlock") { model.unconfirmed != nil }
        return try XCTUnwrap(model.unconfirmed)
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

    private func paymentLink() throws -> URL {
        try url("bitcoin:\(Self.paymentAddress)?amount=0.00012345")
    }

    private func url(_ string: String) throws -> URL {
        try XCTUnwrap(URL(string: string))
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

    /// Waits until the active app has taken the request, to act on it, keep it for the unlock or drop it
    private func waitForDecision(of model: HandoffModel) async throws {
        XCTAssertEqual(model.phase, .active, "only an active app decides")
        try await waitUntil("the active app should decide on the link") {
            if case .arrived = model.stage { false } else { true }
        }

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
        let stage: String
        let lockState: LockState
        let sessionGeneration: UInt64
    }

    var phase = ScenePhase.background
    var stage = ExternalRequestStage.idle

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
        stage = .arrived(ExternalRequest(url))
    }
}

/// The amounts Send was opened with, in order
///
/// The test wallet has scanned nothing, so Send closes itself again soon after it opens, and looking
/// at the routes later can miss it
@MainActor
private final class SendRecorder {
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
private struct HandoffRoot: View {
    @Bindable var model: HandoffModel
    let auth: AuthManager

    var body: some View {
        let inputs = model.current

        Color.clear
            .onChange(of: model.phase) { _, phase in
                if phase == .active { auth.releaseBackgroundLockOnForeground() }
            }
            .modifier(ExternalRequestHandoff(stage: $model.stage, auth: auth))
            .task(id: inputs) { model.updated = inputs }
            .environment(\.scenePhase, model.phase)
    }
}
