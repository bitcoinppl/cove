import CryptoKit
import XCTest

/// Settings must pin the leaf the user compared, not the next one served at the same address
final class NodeCertificateFullLaunchUITests: XCTestCase {
    private let app = XCUIApplication()
    private let node = FakeNodeControl()
    private let endpoint = "ssl://127.0.0.1:\(UITestHostPorts.base + 3)"

    private var alert: XCUIElement { app.alerts["Unrecognized Certificate"] }
    private var url: XCUIElement { app.textFields["Enter URL"] }

    override func setUpWithError() throws {
        try super.setUpWithError()
        continueAfterFailure = false
        try node.reset()
        addTeardownBlock { [node] in try node.reset() }
    }

    private func openElectrumForm() {
        app.launchEnvironment["COVE_UI_TEST_ESPLORA_URL"] = UITestHostPorts.esploraUrl
        app.launch(expecting: app.staticTexts["Welcome to Cove"])
        app.importTestMnemonic()
        openNodeSettings()
        enterElectrumUrl()
    }

    func testImmediateRefusalShowsConnectionErrorWithoutTrust() {
        openElectrumForm()

        // no listener on the reserved port: the connection is refused immediately
        app.tapButton(named: "Save Custom Node")
        let failure = app.staticTexts["Failed to connect to node. Please check the URL and try again."]
        XCTAssertTrue(failure.waitForExistence(timeout: 45), "Expected a connection error for \(endpoint). UI: \(app.debugDescription)")
        assertNoTrustOffer()
        XCTAssertTrue(failure.waitForNonExistence(timeout: 15))
        XCTAssertFalse(loading.exists)
    }

    func testSelectionStaysLockedUntilCertificatePrompt() throws {
        openElectrumForm()
        let fingerprint = try rotateCertificate()
        let otherNode = app.buttons["Custom Esplora"].firstMatch
        XCTAssertTrue(otherNode.isEnabled)

        try save()
        // sample the transition directly because a normal XCTest wait can skip the entire gap
        let deadline = Date().addingTimeInterval(45)
        while Date() < deadline, !alert.exists {
            if !loading.exists, otherNode.isEnabled {
                XCTAssertTrue(alert.exists, "Another node can replace the selection while the old trust prompt is pending")
                break
            }
        }

        XCTAssertTrue(alert.waitForExistence(timeout: 5))
        XCTAssertTrue(alert.staticTexts.matching(NSPredicate(format: "label CONTAINS %@", fingerprint)).firstMatch.exists)
        alert.buttons["Cancel"].tap()
        XCTAssertTrue(alert.waitForNonExistence(timeout: 5))
        otherNode.tap()
        XCTAssertTrue(otherNode.isSelected)
        assertNoTrustOffer()
    }

    func testLeavingAfterCancelDoesNotRetryRejectedNode() throws {
        openElectrumForm()
        try saveAndCheckOffer(rotateCertificate())
        alert.buttons["Cancel"].tap()
        XCTAssertTrue(alert.waitForNonExistence(timeout: 5))

        // a retry after cancellation would now fail over the Settings screen
        try node.reset()
        app.goBack()
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 5))
        XCTAssertFalse(app.staticTexts["Failed to connect to node. Please check the URL and try again."].waitForExistence(timeout: 5))
        relaunchAndCheckSelection("Custom Esplora", endpoint: UITestHostPorts.esploraUrl)
    }

    func testOlderTrustCheckCannotReplaceNewerSave() throws {
        openElectrumForm()
        try saveAndCheckOffer(rotateCertificate())
        _ = try controlRequest(UITestHostPorts.fakeNodeControl, "POST", "electrum-tls/hold")
        alert.buttons["Trust Certificate"].tap()
        XCTAssertTrue(loading.waitForExistence(timeout: 10))

        // the old screen still owns a pending trust check when the new screen saves Esplora
        app.goBack()
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 5))
        app.tapStaticText("Node", until: app.buttons["Custom Electrum"].firstMatch)
        XCTAssertTrue(app.buttons["Custom Esplora"].firstMatch.isSelected)
        app.tapButton(named: "Save Custom Node")
        waitForSuccess()

        _ = try controlRequest(UITestHostPorts.fakeNodeControl, "POST", "electrum-tls/resume")
        let staleSuccess = app.staticText(containing: "Connected to node successfully")
        let replaced = staleSuccess.waitForExistence(timeout: 5)
        relaunchAndCheckSelection("Custom Esplora", endpoint: UITestHostPorts.esploraUrl)
        XCTAssertFalse(replaced, "The previous screen reported a stale save")
    }

    func testTrustPinsOnlyTheCertificateShown() throws {
        openElectrumForm()
        let fingerprint = try rotateCertificate()
        try saveAndCheckOffer(fingerprint)
        alert.buttons["Cancel"].tap()
        XCTAssertTrue(alert.waitForNonExistence(timeout: 5))

        // relaunch without the node override to read the saved choice
        relaunchAndCheckSelection("Custom Esplora", endpoint: UITestHostPorts.esploraUrl)
        enterElectrumUrl()
        try saveAndCheckOffer(fingerprint)
        try save(button: alert.buttons["Trust Certificate"])
        waitForSuccess()

        relaunchAndCheckSelection("Custom Electrum", endpoint: endpoint)
        try save()
        waitForSuccess()

        XCTAssertNotEqual(try rotateCertificate(), fingerprint)
        try save()
        XCTAssertTrue(app.staticText(containing: "different certificate than the one you trusted").waitForExistence(timeout: 45))
        assertNoTrustOffer()
    }

    private func openNodeSettings() {
        app.tapButton(named: "app.sidebar.open")
        app.tapButton(named: "Settings")
        XCTAssertTrue(app.navigationBars["Settings"].waitForExistence(timeout: 10))
        app.tapStaticText("Node", until: app.buttons["Custom Electrum"].firstMatch)
    }

    private func relaunchAndCheckSelection(_ row: String, endpoint: String) {
        app.terminate()
        app.launchEnvironment.removeValue(forKey: "COVE_UI_TEST_ESPLORA_URL")
        app.launch(expecting: app.element("selectedWallet.balance"))
        openNodeSettings()

        XCTAssertTrue(app.buttons[row].firstMatch.isSelected)
        XCTAssertTrue(url.waitForExistence(timeout: 5))
        XCTAssertEqual((url.value as? String)?.trimmingCharacters(in: CharacterSet(charactersIn: "/")), endpoint)
    }

    private func enterElectrumUrl() {
        app.buttons["Custom Electrum"].firstMatch.tap()
        waitUntil(url, matches: NSPredicate(format: "value == %@", "Enter URL"), timeout: 5, "the Electrum form didn't clear the Esplora URL")
        url.tap()
        url.typeTextOnceFocused(endpoint)
        waitUntil(url, matches: NSPredicate(format: "value == %@", endpoint), timeout: 5, "the Electrum URL was not entered")
    }

    private var loading: XCUIElement { app.activityIndicators["Working on it..."] }

    /// an immediate loopback response can finish before the loading popup is presented
    private func save(button: XCUIElement? = nil) throws {
        _ = try controlRequest(UITestHostPorts.fakeNodeControl, "POST", "electrum-tls/hold")
        (button ?? app.buttons["Save Custom Node"]).tap()
        XCTAssertTrue(loading.waitForExistence(timeout: 10))
        _ = try controlRequest(UITestHostPorts.fakeNodeControl, "POST", "electrum-tls/resume")
    }

    private func saveAndCheckOffer(_ fingerprint: String) throws {
        try save()
        XCTAssertTrue(alert.waitForExistence(timeout: 45))
        let message = alert.staticTexts.matching(NSPredicate(format: "label CONTAINS %@", endpoint)).firstMatch
        XCTAssertTrue(message.waitForExistence(timeout: 5))
        XCTAssertTrue(message.label.hasSuffix("\n\n\(fingerprint)"), "wrong fingerprint: \(message.label)")
        XCTAssertTrue(alert.buttons["Trust Certificate"].exists)
    }

    private func assertNoTrustOffer() {
        XCTAssertFalse(alert.exists)
        XCTAssertFalse(app.buttons["Trust Certificate"].exists)
    }

    private func waitForSuccess() {
        let success = app.staticText(containing: "Connected to node successfully")
        XCTAssertTrue(success.waitForExistence(timeout: 45))
        assertNoTrustOffer()
        XCTAssertTrue(success.waitForNonExistence(timeout: 10))
    }

    /// Hashes the fixture's DER independently of Cove's TLS code
    private func rotateCertificate() throws -> String {
        struct Identity: Decodable {
            let certificate: Data
            let port: Int
        }

        let response = try controlRequest(UITestHostPorts.fakeNodeControl, "POST", "electrum-tls")
        let identity = try JSONDecoder().decode(Identity.self, from: response)
        XCTAssertEqual(identity.port, UITestHostPorts.base + 3)
        return SHA256.hash(data: identity.certificate).map { String(format: "%02X", $0) }.joined(separator: ":")
    }
}
