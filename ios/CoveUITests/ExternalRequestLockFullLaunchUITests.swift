import XCTest

/// Opens a payment link while the PIN screen is up, against cove-fake-node
///
/// The link must show nothing before the unlock and open Send once after it. Needs the fake node on
/// the ports `COVE_UI_TEST_PORT_BASE` names, which `xtask ios-ui` (`just ios-ui-background`) starts
/// for every run, and a freshly erased simulator
final class ExternalRequestLockFullLaunchUITests: XCTestCase {
    private static let pin = "135791"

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
        leaveUntilTheAppLocks()
        app.activate()
        app.verifyIdentity(Self.pin)
        assertNothingResumed("after a second unlock")

        // a warm start: the system hands the link to the app it left in the background
        leaveUntilTheAppLocks()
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

    /// Goes to the Home Screen for longer than the foreground grace, so coming back needs the PIN
    private func leaveUntilTheAppLocks() {
        XCUIDevice.shared.press(.home)
        let left = NSPredicate { _, _ in self.app.state != .runningForeground }
        let leftForeground = XCTNSPredicateExpectation(predicate: left, object: nil)
        XCTAssertEqual(XCTWaiter.wait(for: [leftForeground], timeout: 10), .completed, "the app never left the foreground")
        Thread.sleep(forTimeInterval: 4)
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
        XCTAssertFalse(app.textFields["sendFlow.amount"].waitForExistence(timeout: 6), "Send opened \(moment)")
        XCTAssertFalse(app.alerts.firstMatch.exists, "an alert showed \(moment)")
    }
}
