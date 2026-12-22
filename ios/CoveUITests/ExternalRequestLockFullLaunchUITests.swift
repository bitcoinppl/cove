import XCTest

/// Opens a payment link while the PIN screen is up, against cove-fake-node
///
/// A request the app lock was closed for must do nothing, then or after the PIN, and the same link
/// must work once the app is open. Needs the fake node on the ports `COVE_UI_TEST_PORT_BASE` names,
/// which `xtask ios-ui` (`just ios-ui-background`) starts for every run, and a freshly erased
/// simulator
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

    func testAPaymentLinkOpenedBehindTheLockDoesNothingAndWorksOnceUnlocked() throws {
        try app.launchFundedWallet(node: node)
        app.enablePin(Self.pin)
        app.terminate()

        let link = try XCTUnwrap(URL(string: "cove:\(XCUIApplication.externalAddress)?amount=0.0005"))
        let sendToAddress = app.buttons["Send To Address"]
        let pinScreen = app.staticTexts["Enter Cove PIN"]

        // a cold start locks the app before it hands the link over
        app.open(link)
        XCTAssertTrue(pinScreen.waitForExistence(timeout: 30), "a cold start with a PIN should lock the app")
        XCTAssertFalse(sendToAddress.waitForExistence(timeout: 5), "the link acted over the PIN screen")

        app.enterPin(Self.pin)
        XCTAssertTrue(pinScreen.waitForNonExistence(timeout: 10), "the PIN was not accepted")
        XCTAssertTrue(app.element("selectedWallet.balance").waitForExistence(timeout: 15))
        XCTAssertFalse(sendToAddress.waitForExistence(timeout: 8), "a link opened behind the lock acted after the PIN")

        // the app is already open, so the system hands it the link without a relaunch
        XCUIDevice.shared.system.open(link)
        XCTAssertTrue(sendToAddress.waitForExistence(timeout: 20), "the link should work while the app is unlocked")
        XCTAssertFalse(pinScreen.exists, "opening a link in the unlocked app should not lock it")
        sendToAddress.tap()
        app.waitForSendAmountText("0.0005", "the link must open Send with the requested amount")
    }
}
