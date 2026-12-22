@testable import Cove
import CoveCore
import SwiftUI
import XCTest

/// A link or file that waited behind the lock acts once, in the session the unlock opens for it
@MainActor
final class ExternalRequestResumeTests: ExternalRequestTestCase {
    private static let decoyPin = "864208"

    /// A payment link opens Send with its amount after the PIN, asks nothing, and never comes back
    func testAPaymentLinkOpensSendOnceAfterTheUnlock() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let model = try await hostedHandoff(auth)
        let sends = SendRecorder(app)

        // an app that turns active opens a fresh background lock, so lock it only after that
        model.phase = .active
        try await waitForUpdate(of: model)
        auth.lock(reason: .background)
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

    /// Face ID opens the lock while its prompt still keeps the app inactive, so a link that waited
    /// behind the lock must open Send once the app is active, and the next one must ask
    func testALinkThatWaitedThroughFaceIDResumesInTheForeground() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let link = try paymentLink()
        let model = try await hostedHandoff(auth)
        let sends = SendRecorder(app)

        // the prompt can come before or after the app is first active with the link
        for isActiveFirst in [false, true] {
            // a second Send would replace the open one through a loading screen, which this host,
            // still in onboarding, never shows
            app.setRoute([])
            try await settle()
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
            try await waitUntil("the link should open Send once the app is active, not \(sends.summary) at \(model.current)") {
                sends.opened == [Self.paymentSats]
            }

            try await settle()
            XCTAssertEqual(sends.opened, [Self.paymentSats], "the link opened Send twice")
        }

        app.alertState = nil
        model.open(link)
        try await waitForDecision(of: model)
        await ScanManager.shared.startedWork?.value
        assertOffersToPay(app)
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

        let model = try await hostedHandoff(auth)
        let sends = SendRecorder(app)
        model.phase = .active
        try await waitForUpdate(of: model)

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

    /// The user can start something else while the lookup runs, such as another payment, whose draft a
    /// second Send would replace
    func testNavigatingDuringAResumedLookupAsksInstead() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let sends = SendRecorder(app)

        let work = try startResuming(paymentLink(), auth: auth)
        app.pushRoute(.settings(.main))
        await work.value
        try await settle()
        XCTAssertEqual(sends.opened, [], "the link opened Send over what the user started")
        XCTAssertEqual(app.router.routes.last, .settings(.main), "the user should stay where they went")
        assertOffersToPay(app)
    }

    /// Back and the swipe back change the path through the navigation stack's binding, not through the
    /// app manager's own navigation calls
    ///
    /// The lookup starts inside the stack's write, just before the path changes, so it can't finish first
    func testGoingBackDuringAResumedLookupAsksInstead() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let sends = SendRecorder(app)
        let link = try paymentLink()

        for returnsAtOnce in [false, true] {
            let name = returnsAtOnce ? "going back and returning" : "going back"
            app.alertState = nil
            app.setRoute([.settings(.main), .settings(.network)])

            var work: Task<Void, Never>?
            let stack = try await hostedStack(app) { path in
                guard work == nil, path != app.router.routes else { return }

                work = try? self.startResuming(link, auth: auth)
            } afterWrite: {
                if returnsAtOnce { app.navigationPath = [.settings(.main), .settings(.network)] }
            }

            stack.popViewController(animated: false)
            try await waitUntil("\(name) should write the path") { work != nil }
            await work?.value
            try await settle()
            XCTAssertEqual(sends.opened, [], "the link opened Send after \(name)")
            let expected: Route = returnsAtOnce ? .settings(.network) : .settings(.main)
            XCTAssertEqual(app.router.routes.last, expected, "the user should stay where they went")
            assertOffersToPay(app)
        }
    }

    /// A quick return opens the lock without a credential, which must not bring back a link whose wait
    /// ended before the app was active
    func testAQuickReturnRevivesNothingWhoseWaitEnded() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let requests = try Requests(directory: temporaryDirectory(), testCase: self)
        let model = try await hostedHandoff(auth)
        let before = try await snapshot(app)

        let ends: [(String, () -> Void)] = [
            ("a cancelled unlock", { auth.cancelUnlock() }),
            ("another lock", { auth.lock(reason: .background) }),
        ]

        for (name, end) in ends {
            for url in [requests.labels, requests.payment] {
                model.phase = .inactive
                try await waitForUpdate(of: model)
                let work = ScanManager.shared.startedWork

                auth.lock(reason: .background)
                model.open(url)
                end()
                model.phase = .active
                try await waitForDecision(of: model)
                XCTAssertEqual(auth.lockState, .unlocked, "a quick return should open the background lock")
                XCTAssertTrue(model.isIdle, "\(name) should drop \(url.lastPathComponent)")
                XCTAssertEqual(ScanManager.shared.startedWork, work, "\(url.lastPathComponent) started work after \(name)")
                let after = try await snapshot(app)
                XCTAssertEqual(after, before, "\(url.lastPathComponent) acted after \(name)")
            }
        }
    }

    /// Imports and transfers ask first after the unlock, and only a yes in that session acts
    func testImportsWaitForConfirmationAfterTheUnlock() async throws {
        executionTimeAllowance = 180
        let (auth, app) = try await setUpUnlockedWalletApp()
        let requests = try Requests(directory: temporaryDirectory(), testCase: self)
        let model = try await hostedHandoff(auth)
        let before = try await snapshot(app)
        model.phase = .active
        try await waitForUpdate(of: model)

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
        try await waitForUpdate(of: model)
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

    /// A link opened while a question is on screen takes its place, and the question that goes away must
    /// not take the link with it
    func testALinkThatReplacesAQuestionIsKept() async throws {
        executionTimeAllowance = 120
        let (auth, app) = try await setUpUnlockedWalletApp()
        let requests = try Requests(directory: temporaryDirectory(), testCase: self)
        let model = try await hostedHandoff(auth)
        let sends = SendRecorder(app)
        model.phase = .active

        // the question needs a moment to come on screen
        _ = try await unlockToConfirm(requests.labels, model: model, auth: auth)
        try await settle()
        let earlier = ScanManager.shared.startedWork
        try model.open(paymentLink())
        try await waitForDecision(of: model)
        XCTAssertNotEqual(ScanManager.shared.startedWork, earlier, "the question took a link in its session with it")
        await ScanManager.shared.startedWork?.value
        assertOffersToPay(app)
        app.alertState = nil

        _ = try await unlockToConfirm(requests.labels, model: model, auth: auth)
        try await settle()
        auth.lock(reason: .background)
        try model.open(paymentLink())
        try await waitForDecision(of: model)
        XCTAssertTrue(model.isAwaitingUnlock, "the question took a link behind the lock with it")
        unlockWithFaceID(auth)
        try await waitUntil("the link should open Send, not \(sends.summary)") { sends.opened == [Self.paymentSats] }
    }

    // MARK: - Steps

    /// Shows a navigation stack bound to the app's path and returns the controller its Back button pops
    private func hostedStack(
        _ app: AppManager,
        beforeWrite: @escaping ([Route]) -> Void,
        afterWrite: @escaping () -> Void
    ) async throws -> UINavigationController {
        let scene = try XCTUnwrap(UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
        let window = UIWindow(windowScene: scene)
        let path = Binding {
            app.navigationPath
        } set: { path in
            beforeWrite(path)
            app.navigationPath = path
            afterWrite()
        }

        window.rootViewController = UIHostingController(rootView: NavigationStack(path: path) {
            Color.clear.navigationDestination(for: Route.self) { _ in Color.clear }
        })
        window.isHidden = false
        addTeardownBlock { @MainActor in window.isHidden = true }

        func find(in controller: UIViewController) -> UINavigationController? {
            controller as? UINavigationController ?? controller.children.lazy.compactMap(find).first
        }

        let root = try XCTUnwrap(window.rootViewController)
        try await waitUntil("the stack should show every route") {
            find(in: root)?.viewControllers.count == app.router.routes.count + 1
        }

        try await settle()
        return try XCTUnwrap(find(in: root))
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
        // SwiftUI starts a task for only so many changes a frame, so leave the last step's frame first
        try await waitForUpdate(of: model)
        auth.lock(reason: .background)
        model.open(url)
        try await waitForDecision(of: model)
        XCTAssertTrue(model.isAwaitingUnlock, "\(url.lastPathComponent) should wait for the unlock")

        unlockWithFaceID(auth)
        try await waitUntil("\(url.lastPathComponent) should ask after the unlock") { model.unconfirmed != nil }
        return try XCTUnwrap(model.unconfirmed)
    }
}
