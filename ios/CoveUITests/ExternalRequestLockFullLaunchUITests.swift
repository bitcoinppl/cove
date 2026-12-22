import XCTest

/// Opens links while the PIN screen is up, against cove-fake-node
///
/// A link must show nothing before the unlock. After it a payment opens Send once, a KeyTeleport
/// link asks first, and a link whose wait ended does nothing. Needs the fake node on
/// the ports `COVE_UI_TEST_PORT_BASE` names, which `xtask ios-ui` (`just ios-ui-background`) starts
/// for every run, and a freshly erased simulator
final class ExternalRequestLockFullLaunchUITests: XCTestCase {
    private static let pin = "135791"
    private static let decoyPin = "246802"

    /// The receiver request from the KeyTeleport documentation
    private static let transferLink = "https://keyteleport.com/#B$2R0100VHT2AGUUH7KUZUUSTOWOIWHJX3XM7GA2N4BHQOXDFHXLVHVA7K6ZO"

    private var app: XCUIApplication!
    private var node: FakeNodeControl!

    override func setUp() {
        super.setUp()
        continueAfterFailure = false

        app = XCUIApplication()
        node = FakeNodeControl()
        app.launchEnvironment["COVE_FEE_URL"] = "\(UITestHostPorts.esploraUrl)/api/v1/fees/recommended"
        app.launchEnvironment["COVE_PRICE_URL"] = "\(UITestHostPorts.esploraUrl)/api/v1/prices"
    }

    func testAPaymentLinkOpenedBehindTheLockOpensSendOnceAfterTheUnlock() throws {
        try app.launchFundedWallet(node: node)
        app.enablePin(Self.pin)
        app.terminate()

        // a cold start locks the app before it hands the link over
        try app.open(paymentLink(btc: "0.0005"))
        assertNothingShowsOverTheLock()
        app.verifyIdentity(Self.pin)
        assertSendOpened(btc: "0.0005")

        // the link is used up, so neither going back nor another unlock opens Send again
        app.goBack()
        assertNothingResumed("after going back from Send")
        app.leaveUntilItLocks()
        app.activate()
        app.verifyIdentity(Self.pin)
        assertNothingResumed("after a second unlock")

        // a warm start: the system hands the link to the app it left in the background
        app.leaveUntilItLocks()
        try XCUIDevice.shared.system.open(paymentLink(btc: "0.0007"))
        assertNothingShowsOverTheLock()
        app.verifyIdentity(Self.pin)
        assertSendOpened(btc: "0.0007")
        app.goBack()
        assertNothingResumed("after going back from the second Send")

        // the unlocked app still asks what to do with the address
        try XCUIDevice.shared.system.open(paymentLink(btc: "0.0009"))
        XCTAssertTrue(sendToAddress.waitForExistence(timeout: 20), "the link should work while the app is unlocked")
        XCTAssertFalse(pinScreen.exists, "opening a link in the unlocked app should not lock it")
        sendToAddress.tap()
        app.waitForSendAmountText("0.0009", "the link must open Send with the requested amount")
    }

    func testALinkWhoseWaitEndedOpensNothing() throws {
        try app.launchFundedWallet(node: node)
        app.enablePin(Self.pin)
        app.enableDecoyPin(Self.decoyPin)
        app.terminate()

        // leaving the PIN screen locks the app again
        try app.open(paymentLink(btc: "0.0005"))
        assertNothingShowsOverTheLock()
        app.leaveUntilItLocks()
        app.activate()
        app.verifyIdentity(Self.pin)
        assertNothingResumed("after leaving the PIN screen")

        // the decoy PIN must not show that the main wallets had a link waiting
        app.leaveUntilItLocks()
        try XCUIDevice.shared.system.open(paymentLink(btc: "0.0007"))
        assertNothingShowsOverTheLock()
        app.verifyIdentity(Self.decoyPin)
        XCTAssertTrue(app.element("selectedWallet.balance").waitForNonExistence(timeout: 15), "the decoy PIN shows the main wallet")
        assertNothingShows("in decoy mode")

        app.leaveUntilItLocks()
        app.activate()
        app.verifyIdentity(Self.pin)
        assertNothingResumed("back in main mode")
    }

    func testAKeyTeleportLinkOpenedBehindTheLockAsksAfterTheUnlock() throws {
        try app.launchFundedWallet(node: node)
        app.enablePin(Self.pin)
        app.terminate()

        let link = try XCTUnwrap(URL(string: Self.transferLink))
        let question = app.alerts["Continue KeyTeleport?"]

        // only a KeyTeleport send asks for the receiver's code, after its wallet is picked
        let send = app.textFields["Receiver Code"]
        let pickWallet = app.staticTexts["Wallet"]

        app.open(link)
        assertNothingShowsOverTheLock()
        app.verifyIdentity(Self.pin)
        XCTAssertTrue(question.waitForExistence(timeout: 20), "the link should ask after the unlock")
        XCTAssertFalse(send.exists || pickWallet.exists, "KeyTeleport opened before the user agreed")
        question.buttons["Cancel"].tap()
        assertNothingResumed("after declining")

        app.terminate()
        app.open(link)
        assertNothingShowsOverTheLock()
        app.verifyIdentity(Self.pin)
        XCTAssertTrue(question.waitForExistence(timeout: 20), "the link should ask after the unlock")
        question.buttons["Continue"].tap()
        XCTAssertTrue(send.waitForExistence(timeout: 20) || pickWallet.exists, "agreeing should open KeyTeleport")
    }

    // MARK: - Steps

    private var pinScreen: XCUIElement {
        app.staticTexts["Enter Cove PIN"]
    }

    private var sendToAddress: XCUIElement {
        app.buttons["Send To Address"]
    }

    private func paymentLink(btc: String) throws -> URL {
        try XCTUnwrap(URL(string: "cove:\(XCUIApplication.externalAddress)?amount=\(btc)"))
    }

    private func assertNothingShowsOverTheLock() {
        XCTAssertTrue(pinScreen.waitForExistence(timeout: 30), "the app should be locked")
        XCTAssertFalse(app.alerts.firstMatch.waitForExistence(timeout: 5), "an alert showed over the lock screen")
        XCTAssertFalse(app.textFields["sendFlow.amount"].exists, "Send opened behind the lock")
        XCTAssertFalse(app.staticText(containing: XCUIApplication.externalAddress).exists, "the lock screen shows the address")
    }

    private func assertSendOpened(btc: String) {
        app.waitForSendAmountText(btc, "the link must open Send with the requested amount after the unlock")
        XCTAssertFalse(app.alerts.firstMatch.waitForExistence(timeout: 3), "the resumed link asked something first")
    }

    private func assertNothingResumed(_ moment: String) {
        XCTAssertTrue(app.element("selectedWallet.balance").waitForExistence(timeout: 15), "the wallet never showed \(moment)")
        assertNothingShows(moment)
    }

    private func assertNothingShows(_ moment: String) {
        XCTAssertFalse(app.textFields["sendFlow.amount"].waitForExistence(timeout: 6), "Send opened \(moment)")
        XCTAssertFalse(app.alerts.firstMatch.exists, "an alert showed \(moment)")
    }
}
