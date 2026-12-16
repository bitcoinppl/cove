import XCTest

/// Tor stays out of Settings until it has been on: the node screen links to the Tor screen while
/// Tor is off and shows the mode while it's on, the proxy form refuses an address that isn't
/// host:port and saves a valid one, the sidebar ends with a Tor line while it's on, and once Tor
/// has been on Settings keeps its Tor row
///
/// Nothing listens on the test proxy's port, so the test checks only what the screen shows, which
/// doesn't need the proxy to carry traffic. Needs the fake node, which `xtask ios-ui`
/// (`just ios-ui-background`) starts for every run
final class TorSettingsFullLaunchUITests: XCTestCase {
    private static let esploraUrl = UITestHostPorts.esploraUrl

    private var app: XCUIApplication!

    override func setUp() {
        super.setUp()
        continueAfterFailure = false

        app = XCUIApplication()
        app.launchEnvironment["COVE_UI_TEST_ESPLORA_URL"] = Self.esploraUrl
    }

    func testTorOpensFromTheNodeScreenAndStaysInSettingsOnceUsed() {
        app.launch(expecting: app.staticTexts["Welcome to Cove"])
        app.importTestMnemonic()
        openSettings()

        // a fresh install has never used Tor, so Settings doesn't list it
        let settingsTorValue = app.staticTexts["settings.tor.value"]
        XCTAssertTrue(app.staticTexts["Node"].waitForExistence(timeout: 10), "Settings has no Node row")
        XCTAssertFalse(settingsTorValue.exists, "Settings lists Tor before it was ever turned on")

        openNode()
        let torLink = app.buttons["node.tor.link"]
        XCTAssertTrue(torLink.waitForExistence(timeout: 10), "the node screen has no link to Tor while it's off")
        torLink.tap()
        XCTAssertTrue(app.navigationBars["Tor"].waitForExistence(timeout: 10), "the node screen's link never opened the Tor screen")

        let status = app.staticTexts["tor.status"]
        XCTAssertTrue(status.waitForExistence(timeout: 10), "the Tor screen never showed its status")
        waitForLabel(status, equalTo: "Off", timeout: 5)
        XCTAssertTrue(app.buttons["tor.mode.off"].isSelected, "a fresh install didn't start with Tor off")

        // most people never use a proxy, so it waits under Advanced
        XCTAssertFalse(app.buttons["tor.mode.proxy"].exists, "the proxy option shows before Advanced is opened")
        app.tapButton(named: "tor.mode.advanced")

        // picking the proxy only opens its form, so nothing is saved yet, and the screen says what
        // stays in use instead of showing the old mode's status under the proxy's checkmark
        app.tapButton(named: "tor.mode.proxy")
        let field = app.textFields["tor.proxy.address"]
        XCTAssertTrue(field.waitForExistence(timeout: 5), "picking Tor proxy never showed the proxy form")
        let notSaved = app.staticTexts["tor.proxy.notSaved"]
        XCTAssertTrue(notSaved.waitForExistence(timeout: 5), "an unsaved proxy didn't say what stays in use")
        waitForLabel(notSaved, equalTo: "Tor stays off until you tap Use Proxy.", timeout: 5)
        XCTAssertFalse(status.exists, "Status showed the saved mode's state while the proxy wasn't saved: \(status.label)")

        replaceText(in: field, with: "not a proxy")
        app.tapButton(named: "tor.proxy.use")
        let error = app.staticTexts["tor.proxy.error"]
        XCTAssertTrue(error.waitForExistence(timeout: 5), "an invalid proxy address showed no error")
        XCTAssertFalse(error.label.isEmpty, "the proxy error has no text")
        XCTAssertFalse(status.exists, "Status showed the saved mode's state after a refused proxy address")

        // editing the address clears the old error
        replaceText(in: field, with: "127.0.0.1:9")
        XCTAssertTrue(error.waitForNonExistence(timeout: 5), "the proxy error stayed after the address changed")
        app.tapButton(named: "tor.proxy.use")
        XCTAssertTrue(status.waitForExistence(timeout: 15), "Status never came back once the proxy was saved")
        waitForLabel(status, equalTo: "Using proxy", timeout: 15)
        XCTAssertFalse(error.exists, "a valid proxy address showed an error")
        XCTAssertFalse(notSaved.exists, "the screen still says the proxy isn't saved after Use Proxy")

        editTheSavedProxyAddress(field: field, status: status, notSaved: notSaved)
        checkConnectionThroughAClosedProxy()

        checkTheNodeScreenShowsTor(torLink: torLink)

        // the sidebar ends with a line saying how Cove connects while Tor is on, and it opens the
        // Tor screen
        app.goBack()
        checkTorLines(reading: "Using your Tor proxy")
        app.tapButton(named: "tor.mode.off")
        waitForLabel(status, equalTo: "Off", timeout: 15)
        XCTAssertTrue(field.waitForNonExistence(timeout: 5), "turning Tor off left the proxy form open")

        // Tor has been on, so Settings keeps its row even with Tor off
        app.goBack()
        dismissNodeConnectionFailed()
        openSettings()
        XCTAssertTrue(settingsTorValue.waitForExistence(timeout: 10), "Settings dropped Tor after it had been on")
        waitForLabel(settingsTorValue, equalTo: "Off", timeout: 5)

        openNode()
        XCTAssertTrue(torLink.waitForExistence(timeout: 10), "the node screen lost its link to Tor once Tor was off")
    }

    /// Tor can't reach a node on the local network, so a local node connects directly while Tor
    /// is on, and the node screen says so. Nothing listens on the test proxy, so a refresh sent
    /// through it would fail and ask to change node instead of finding the new coin
    func testALocalNodeStillConnectsWhileTorIsOn() throws {
        let node = FakeNodeControl()
        try app.launchFundedWallet(node: node)

        openSettings()
        openNode()
        app.tapButton(named: "node.tor.link")
        let status = app.staticTexts["tor.status"]
        XCTAssertTrue(status.waitForExistence(timeout: 10), "the Tor screen never showed its status")
        app.tapButton(named: "tor.mode.advanced")
        app.tapButton(named: "tor.mode.proxy")
        replaceText(in: app.textFields["tor.proxy.address"], with: "127.0.0.1:9")
        app.tapButton(named: "tor.proxy.use")
        waitForLabel(status, equalTo: "Using proxy", timeout: 15)

        _ = try node.fundWallet(mnemonic: XCUIApplication.testMnemonic, sats: [50000])
        try node.mine()

        // the node screen says the local node skips Tor while everything else goes through it
        app.goBack()
        let footer = app.staticTexts.matching(identifier: "node.tor.footer")
        ScreenReachability(app: app).scrollDown(untilExists: footer)
        XCTAssertTrue(footer.firstMatch.waitForExistence(timeout: 10), "the node screen has no Tor footer")
        waitUntil(
            footer.firstMatch,
            matches: NSPredicate(format: "label BEGINSWITH %@", "Your node is on your local network"),
            timeout: 5,
            "the node screen didn't say the local node connects directly"
        )

        // back through Settings to the wallet
        app.goBack()
        app.goBack()

        let balance = app.element("selectedWallet.balance")
        XCTAssertTrue(balance.waitForExistence(timeout: 10), "going back never reached the wallet")
        pullToRefresh(from: balance)

        let nodeFailed = app.alerts["Node Connection Failed"]
        XCTAssertFalse(nodeFailed.waitForExistence(timeout: 10), "a local node failed while Tor was on")
        app.assertBalance(sats: 250_000, timeout: 60)
        XCTAssertFalse(nodeFailed.exists, "a local node failed while Tor was on")
    }

    // MARK: - Steps

    /// Drags the wallet down from its balance far enough to start a refresh
    private func pullToRefresh(from balance: XCUIElement) {
        let start = balance.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5))
        start.press(forDuration: 0.1, thenDragTo: start.withOffset(CGVector(dx: 0, dy: 400)))
    }

    /// Edits the saved proxy's address and puts it back, checking that Status steps aside while the
    /// form holds an address that isn't saved
    private func editTheSavedProxyAddress(field: XCUIElement, status: XCUIElement, notSaved: XCUIElement) {
        // a new address in the form isn't saved until Use Proxy, so Status, which describes the
        // saved proxy, steps aside until the form matches it again
        // one more digit makes the address differ from the saved one wherever the tap puts the
        // caret, which a tap in a focused field doesn't reliably put at the end
        field.coordinate(withNormalizedOffset: CGVector(dx: 0.98, dy: 0.5)).tap()
        field.typeTextOnceFocused("0")
        waitUntil(field, matches: NSPredicate(format: "value != %@", "127.0.0.1:9"), timeout: 5, "the proxy field didn't take the extra digit")
        XCTAssertTrue(notSaved.waitForExistence(timeout: 5), "an edited proxy address didn't say the saved proxy stays in use")
        waitForLabel(notSaved, equalTo: "Cove keeps using your saved proxy until you tap Use Proxy.", timeout: 5)
        XCTAssertFalse(status.exists, "Status described the saved proxy next to a different unsaved address")

        // the caret is still after the typed digit, so one delete gives back the saved address
        field.typeTextOnceFocused(XCUIKeyboardKey.delete.rawValue)
        waitUntil(field, matches: NSPredicate(format: "value == %@", "127.0.0.1:9"), timeout: 5, "the proxy field didn't drop the typed digit")
        XCTAssertTrue(status.waitForExistence(timeout: 5), "Status didn't come back once the form matched the saved proxy")
        waitForLabel(status, equalTo: "Using proxy", timeout: 5)
        XCTAssertFalse(notSaved.exists, "the screen still says the proxy isn't saved once the form matches it")

        // Use Proxy on the saved address changes nothing and puts the keyboard away
        app.tapButton(named: "tor.proxy.use")
        waitForLabel(status, equalTo: "Using proxy", timeout: 5)
    }

    private func checkConnectionThroughAClosedProxy() {
        // nothing listens on the proxy's port, so the check fails, and it says it couldn't reach
        // the check service rather than showing a Rust crash
        app.tapButton(named: "tor.checkConnection")
        let checkResult = app.staticTexts["tor.checkConnection.result"]
        XCTAssertTrue(checkResult.waitForExistence(timeout: 20), "Check Connection showed no result")
        waitUntil(
            checkResult,
            matches: NSPredicate(format: "label BEGINSWITH %@", "could not reach the Tor check service"),
            timeout: 20,
            "Check Connection through a closed proxy didn't say it couldn't reach the check service"
        )
        XCTAssertFalse(checkResult.label.contains("Panic"), "Check Connection crashed in Rust: \(checkResult.label)")
    }

    /// With Tor on, the node screen shows how it connects instead of the link, and its Tor row
    /// opens the Tor screen; starts on the Tor screen and ends on the node screen
    private func checkTheNodeScreenShowsTor(torLink: XCUIElement) {
        // with Tor on, the node screen shows how it connects instead of the link
        app.goBack()
        let nodeTorValue = app.staticTexts["node.tor.value"]
        XCTAssertTrue(nodeTorValue.waitForExistence(timeout: 10), "the node screen doesn't show Tor while it's on")
        waitForLabel(nodeTorValue, equalTo: "Proxy", timeout: 5)
        XCTAssertFalse(torLink.exists, "the node screen still offers to turn Tor on while it's on")

        nodeTorValue.tap()
        XCTAssertTrue(app.navigationBars["Tor"].waitForExistence(timeout: 10), "the node screen's Tor row never opened the Tor screen")
        app.goBack()
        XCTAssertTrue(nodeTorValue.waitForExistence(timeout: 10), "going back from Tor didn't return to the node screen")
    }

    /// Checks that Settings leaves Tor's status to its row, then checks the sidebar's Tor line and
    /// taps it to open the Tor screen; starts on Settings
    private func checkTorLines(reading expected: String) {
        // a proxy's health shows only when a connection runs through it, so its row has no badge
        XCTAssertFalse(app.staticTexts["settings.tor.badge"].exists, "Settings' Tor row shows a badge for a proxy")
        assertSettingsHasNoTorLine()

        app.goBack()
        dismissNodeConnectionFailed()
        app.tapButton(named: "app.sidebar.open")
        let sidebarLine = app.buttons["sidebar.torStatus"]
        XCTAssertTrue(sidebarLine.waitForExistence(timeout: 10), "the sidebar has no Tor line while Tor is on")
        waitForLabel(sidebarLine, equalTo: expected, timeout: 5)

        app.tapButton(named: "sidebar.torStatus", until: app.navigationBars["Tor"])

        // a saved proxy keeps Advanced open, so its checkmark shows
        let proxyOption = app.buttons["tor.mode.proxy"]
        XCTAssertTrue(proxyOption.waitForExistence(timeout: 5), "a saved proxy's option hid under Advanced")
        XCTAssertTrue(proxyOption.isSelected, "the saved proxy's option isn't checked")
    }

    /// Nothing listens on the test proxy, so the wallet's scan through it fails and the wallet
    /// screen asks whether to change node once it shows
    private func dismissNodeConnectionFailed() {
        let alert = app.alerts["Node Connection Failed"]
        guard alert.waitForExistence(timeout: 5) else { return }

        alert.buttons["Cancel"].tap()
        XCTAssertTrue(alert.waitForNonExistence(timeout: 10), "the node connection alert stayed after Cancel")
    }

    /// Settings ends at About with no Tor line, since its Tor row shows the status
    private func assertSettingsHasNoTorLine() {
        let screen = ScreenReachability(app: app)
        screen.scrollDown(untilExists: app.staticTexts.matching(identifier: "About"))
        XCTAssertTrue(app.staticTexts["About"].waitForExistence(timeout: 10), "Settings has no About row")

        // the list builds only what's near the screen, so it scrolls past About to where the line
        // would be
        screen.scroll(revealingContentBelow: true)
        let settingsLine = app.buttons["settings.torStatus"]
        XCTAssertFalse(settingsLine.exists, "Settings shows a Tor line under About: \(settingsLine.label)")
    }

    /// Opens Settings from the wallet's sidebar
    private func openSettings() {
        app.tapButton(named: "app.sidebar.open")
        app.tapButton(named: "Settings")
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 10))
    }

    /// Opens the node screen from Settings
    private func openNode() {
        // the Settings row is a title with a tap gesture, while node rows read as buttons
        app.staticTexts["Node"].tap()
        XCTAssertTrue(app.buttons["Custom Electrum"].firstMatch.waitForExistence(timeout: 10), "the Node row never opened the node screen")
    }

    /// Clears the field and types the text, as a user editing the prefilled address would
    private func replaceText(in field: XCUIElement, with text: String) {
        XCTAssertTrue(field.waitForExistence(timeout: 5))

        // the address is right-aligned, so a tap at the trailing edge puts the caret after it and
        // the deletes clear all of it, where a tap in a focused field's middle would split it
        field.coordinate(withNormalizedOffset: CGVector(dx: 0.98, dy: 0.5)).tap()

        let current = field.value as? String ?? ""
        let deletes = String(repeating: XCUIKeyboardKey.delete.rawValue, count: current.count)
        field.typeTextOnceFocused(deletes + text)
        waitUntil(field, matches: NSPredicate(format: "value == %@", text), timeout: 5, "the proxy field didn't take the typed address")
    }
}
