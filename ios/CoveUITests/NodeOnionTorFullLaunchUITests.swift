import XCTest

/// The node screen turns on Tor for a .onion node: with Tor off, a .onion URL changes the save
/// button to connect through Tor and says so, a clearnet URL keeps the plain save, and tapping
/// it starts Tor instead of failing with a pointer to the Tor screen. Someone who runs their own
/// Tor proxy can pick it instead, and comes back to the form they were filling in
///
/// The built-in test stops at the loading popup, since finishing needs built-in Tor to reach the
/// real Tor network. Needs the fake node, which `xtask ios-ui` (`just ios-ui-background`) starts
/// for every run
final class NodeOnionTorFullLaunchUITests: XCTestCase {
    private static let esploraUrl = UITestHostPorts.esploraUrl
    private static let onionUrl = "tcp://fakenodeaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.onion:50001"
    private static let clearnetUrl = "ssl://electrum.example.com:50002"

    private var app: XCUIApplication!

    override func setUp() {
        super.setUp()
        continueAfterFailure = false

        app = XCUIApplication()
        app.launchEnvironment["COVE_UI_TEST_ESPLORA_URL"] = Self.esploraUrl
    }

    func testAnOnionUrlWithTorOffSavesByTurningOnTor() {
        app.launch(expecting: app.staticTexts["Welcome to Cove"])
        app.importTestMnemonic()
        openCustomElectrumForm()

        let url = app.textFields.matching(NSPredicate(format: "placeholderValue == %@", "Enter URL")).firstMatch
        let connectThroughTor = app.buttons["Connect through Tor"]
        let plainSave = app.buttons["Save Custom Node"]
        let torNote = app.staticText(containing: "Cove will turn on built-in Tor")

        replaceText(in: url, with: Self.onionUrl)
        XCTAssertTrue(connectThroughTor.waitForExistence(timeout: 5), "a .onion URL with Tor off didn't offer to connect through Tor")
        XCTAssertTrue(torNote.waitForExistence(timeout: 5), "the form didn't say saving turns on Tor")

        replaceText(in: url, with: Self.clearnetUrl)
        XCTAssertTrue(plainSave.waitForExistence(timeout: 5), "a clearnet URL lost the plain save")
        XCTAssertTrue(torNote.waitForNonExistence(timeout: 5), "a clearnet URL still says saving turns on Tor")

        replaceText(in: url, with: Self.onionUrl)
        app.tapButton(named: "Connect through Tor")
        XCTAssertTrue(
            app.staticText(containing: "Turning on Tor").waitForExistence(timeout: 10),
            "saving a .onion node didn't start Tor"
        )
    }

    func testAnOnionUrlCanUseAProxyInsteadOfBuiltInTor() {
        app.launch(expecting: app.staticTexts["Welcome to Cove"])
        app.importTestMnemonic()
        openCustomElectrumForm()

        let url = app.textFields.matching(NSPredicate(format: "placeholderValue == %@", "Enter URL")).firstMatch
        replaceText(in: url, with: Self.onionUrl)

        let proxyLink = app.buttons["node.tor.proxyLink"]
        XCTAssertTrue(proxyLink.waitForExistence(timeout: 5), "a .onion URL with Tor off didn't offer a proxy instead")
        proxyLink.tap()
        XCTAssertTrue(app.navigationBars["Tor"].waitForExistence(timeout: 10), "the proxy link never opened the Tor screen")

        // leaving the form for the Tor screen doesn't save the node, which would turn on built-in Tor
        let status = app.staticTexts["tor.status"]
        XCTAssertTrue(status.waitForExistence(timeout: 10), "the Tor screen never showed its status")
        waitForLabel(status, equalTo: "Off", timeout: 5)

        // the link opens Advanced, where the proxy waits, and its form starts with Orbot's
        // address, so Use Proxy saves it as is
        XCTAssertTrue(app.buttons["tor.mode.proxy"].waitForExistence(timeout: 5), "the proxy link left the proxy option hidden under Advanced")
        app.tapButton(named: "tor.mode.proxy")
        app.tapButton(named: "tor.proxy.use")
        waitForLabel(status, equalTo: "Using proxy", timeout: 15)

        app.goBack()
        XCTAssertTrue(
            app.buttons["Save Custom Node"].waitForExistence(timeout: 10),
            "with a proxy on, the .onion URL still turns on built-in Tor"
        )
        waitUntil(url, matches: NSPredicate(format: "value == %@", Self.onionUrl), timeout: 5, "the form lost the .onion URL while the Tor screen was open")
        XCTAssertFalse(app.staticText(containing: "Cove will turn on built-in Tor").exists, "with a proxy on, the form still says it turns on built-in Tor")
    }

    func testLeavingAnOnionUrlWithTorOffKeepsTorOff() {
        app.launch(expecting: app.staticTexts["Welcome to Cove"])
        app.importTestMnemonic()
        openCustomElectrumForm()

        let url = app.textFields.matching(NSPredicate(format: "placeholderValue == %@", "Enter URL")).firstMatch
        replaceText(in: url, with: Self.onionUrl)
        XCTAssertTrue(app.buttons["Connect through Tor"].waitForExistence(timeout: 5), "a .onion URL with Tor off didn't offer to connect through Tor")

        // leaving saves an edited form, but turning on Tor takes the button's tap, as on Android
        app.goBack()
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 10), "Back never returned to Settings")
        XCTAssertFalse(
            app.staticText(containing: "Turning on Tor").waitForExistence(timeout: 5),
            "leaving the form with a .onion URL turned on Tor without a tap on Connect through Tor"
        )
    }

    // MARK: - Steps

    /// Opens Settings, then the node screen, and picks the custom Electrum form
    private func openCustomElectrumForm() {
        app.tapButton(named: "app.sidebar.open")
        app.tapButton(named: "Settings")
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 10))

        // Settings rows are titles with a tap gesture, while node rows read as buttons
        app.staticTexts["Node"].tap()
        let customElectrum = app.buttons["Custom Electrum"].firstMatch
        XCTAssertTrue(customElectrum.waitForExistence(timeout: 10), "the Node row never opened the node screen")
        customElectrum.tap()
    }

    /// Clears the field and types the text, as a user editing the URL would
    private func replaceText(in field: XCUIElement, with text: String) {
        XCTAssertTrue(field.waitForExistence(timeout: 5), "the custom node form has no URL field")

        // a tap at the trailing edge puts the caret after the text, so the deletes clear all of it
        field.coordinate(withNormalizedOffset: CGVector(dx: 0.98, dy: 0.5)).tap()

        let current = field.value as? String ?? ""
        let placeholder = field.placeholderValue ?? ""
        let typed = current == placeholder ? 0 : current.count
        let deletes = String(repeating: XCUIKeyboardKey.delete.rawValue, count: typed)
        field.typeTextOnceFocused(deletes + text)
        waitUntil(field, matches: NSPredicate(format: "value == %@", text), timeout: 5, "the URL field didn't take the typed URL")
    }
}
