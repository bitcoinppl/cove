import XCTest

/// The node screen turns on Tor for a .onion node: with Tor off, a .onion URL changes the save
/// button to connect through Tor and says so, a clearnet URL keeps the plain save, and tapping
/// it starts Tor instead of failing with a pointer to the Tor screen
///
/// The test stops at the loading popup, since finishing needs built-in Tor to reach the real
/// Tor network. Needs the fake node, which `xtask ios-ui` (`just ios-ui-background`) starts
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

    // MARK: - Steps

    /// Opens Settings, then the node screen, and picks the custom Electrum form
    private func openCustomElectrumForm() {
        app.tapButton(named: "app.sidebar.open")
        app.tapButton(named: "Settings")
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 10))

        // the rows are titles with a tap gesture, not buttons
        app.staticTexts["Node"].tap()
        let customElectrum = app.staticTexts["Custom Electrum"]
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
