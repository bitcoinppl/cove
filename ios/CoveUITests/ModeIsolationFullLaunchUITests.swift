import XCTest

/// Switches the real app between the main and decoy PINs with a sheet open, and checks that no
/// sheet shows on the lock screen or in the other mode, and that each mode can still open its own
///
/// Needs the fake node, which `xtask ios-ui` (`just ios-ui-background`) starts for every run
final class ModeIsolationFullLaunchUITests: XCTestCase {
    private static let mainPin = "135791"
    private static let decoyPin = "246802"

    private var app: XCUIApplication!

    /// The scanner sheet's zoom button, which nothing else in the app shows
    private var scanner: XCUIElement {
        app.buttons["1x"]
    }

    override func setUp() {
        super.setUp()
        continueAfterFailure = false

        app = XCUIApplication()
        app.launchEnvironment["COVE_UI_TEST_ESPLORA_URL"] = UITestHostPorts.esploraUrl
    }

    func testAnOpenSheetNeverCrossesTheLockOrAModeSwitch() {
        app.launch(expecting: app.staticTexts["Welcome to Cove"])
        app.importTestMnemonic()
        app.enablePin(Self.mainPin)
        enableDecoyPin()
        let balance = app.element("selectedWallet.balance")

        // main to main keeps the session, whose wallet and scanner still work after the unlock
        openScanner()
        lockByLeavingTheApp()
        app.verifyIdentity(Self.mainPin)
        XCTAssertTrue(balance.waitForExistence(timeout: 20), "the main PIN didn't open the main wallet")
        assertNoSheet("after the main PIN")

        // main to decoy
        openScanner()
        lockByLeavingTheApp()
        app.verifyIdentity(Self.decoyPin)
        XCTAssertTrue(balance.waitForNonExistence(timeout: 10), "the decoy PIN still shows the main wallet")
        assertNoSheet("after the decoy PIN")

        // decoy to main, with a wallet and an open sheet in decoy mode
        app.importTestMnemonicFromAddWallet()
        XCTAssertTrue(balance.waitForExistence(timeout: 30), "decoy mode couldn't open its own wallet")
        openScanner()
        lockByLeavingTheApp()
        app.verifyIdentity(Self.mainPin)
        XCTAssertTrue(balance.waitForExistence(timeout: 20), "the main PIN didn't return to the main wallet")
        assertNoSheet("after returning to main mode")

        openScanner()
    }

    // MARK: - Steps

    private func openScanner() {
        // the toolbar's scan button is an icon, labelled on some iOS versions and only identified
        // by its symbol on others
        let scan = app.buttons.matching(NSPredicate(format: "label ==[c] %@ OR identifier == %@", "QR Code", "qrcode")).firstMatch
        XCTAssertTrue(scan.waitForExistence(timeout: 10), "the wallet screen's QR scanner button is missing")

        for _ in 0 ..< 3 where !scanner.exists {
            if scan.isHittable { scan.tap() }
            _ = scanner.waitForExistence(timeout: 5)
        }

        XCTAssertTrue(scanner.exists, "the QR scanner never opened")
    }

    /// A sheet that is about to show takes a moment, so this waits before it counts none
    private func assertNoSheet(_ moment: String) {
        XCTAssertFalse(scanner.waitForExistence(timeout: 3), "the scanner showed \(moment)")
    }

    private func enableDecoyPin() {
        app.tapButton(named: "app.sidebar.open")
        app.tapButton(named: "Settings")
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 10))

        // Settings builds a row only once it is near the screen, and this one starts below it
        let toggles = app.switches.matching(identifier: "Enable Decoy PIN")
        for _ in 0 ..< 6 where !toggles.firstMatch.waitForExistence(timeout: 2) {
            app.swipeUp(velocity: .slow)
        }

        let toggle = ScreenReachability(app: app)
            .assertReachable(toggles, "settings: Enable Decoy PIN", needsHit: true)
        toggle.switches.firstMatch.tap()
        app.tapButton(named: "Yes, Enable Decoy PIN")
        XCTAssertTrue(app.staticTexts["Enter Decoy PIN"].waitForExistence(timeout: 10))
        app.enterPin(Self.decoyPin)
        XCTAssertTrue(app.staticTexts["Confirm Decoy PIN"].waitForExistence(timeout: 5))
        app.enterPin(Self.decoyPin)
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 10))
        XCTAssertEqual(toggle.value as? String, "1", "the decoy PIN was not saved")

        app.goBack()
        XCTAssertTrue(app.element("selectedWallet.balance").waitForExistence(timeout: 10))
    }

    /// Stays on the Home Screen for longer than the foreground grace, so the app locks, then checks
    /// the lock screen comes back with no sheet over it
    private func lockByLeavingTheApp() {
        XCUIDevice.shared.press(.home)
        let left = NSPredicate { _, _ in self.app.state != .runningForeground }
        let leftForeground = XCTNSPredicateExpectation(predicate: left, object: nil)
        XCTAssertEqual(XCTWaiter.wait(for: [leftForeground], timeout: 10), .completed, "the app never left the foreground")
        Thread.sleep(forTimeInterval: 4)

        app.activate()
        XCTAssertTrue(app.staticTexts["Enter Cove PIN"].waitForExistence(timeout: 10), "the app came back without its lock screen")
        assertNoSheet("over the lock screen")
    }
}
