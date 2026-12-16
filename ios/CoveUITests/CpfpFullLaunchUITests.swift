import XCTest

/// A small receipt must not hide the extra input or dilute the fee warning
final class CpfpFullLaunchUITests: XCTestCase {
    func testConfirmShowsConfirmedFundsAndWarnsBeforeSigning() throws {
        continueAfterFailure = false
        let node = FakeNodeControl()
        try node.reset()
        let mnemonic = XCUIApplication.testMnemonic
        let confirmed = try node.fundWallet(mnemonic: mnemonic, sats: [50000])[0]
        let receipt = try node.fundWallet(mnemonic: mnemonic, sats: [500], firstIndex: 1, confirm: false, feeSats: 90)[0]

        let app = XCUIApplication()
        app.launchEnvironment["COVE_UI_TEST_ESPLORA_URL"] = UITestHostPorts.esploraUrl
        app.launchEnvironment["COVE_FEE_URL"] = "\(UITestHostPorts.esploraUrl)/api/v1/fees/recommended"
        app.launch(expecting: app.staticTexts["Welcome to Cove"])
        app.importTestMnemonic()
        let row = app.element("transactionRow.\(receipt.txid)")
        XCTAssertTrue(row.waitForExistence(timeout: 120))
        XCTAssertTrue(app.staticTexts["Checking wallet history"].waitForNonExistence(timeout: 120))
        row.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).press(forDuration: 1.2)
        let speedUp = app.buttons.matching(NSPredicate(format: "label BEGINSWITH %@", "Speed Up")).firstMatch
        XCTAssertTrue(speedUp.waitForExistence(timeout: 10))
        speedUp.tap()
        XCTAssertTrue(app.element("speedUp.package").waitForExistence(timeout: 30))
        app.buttons["speedUp.continue"].tap()
        let accept = app.buttons["Speed Up Anyway"]
        XCTAssertTrue(accept.waitForExistence(timeout: 30))
        XCTAssertTrue(try node.broadcasts().isEmpty)
        accept.tap()
        let funds = app.element("sendFlowConfirm.confirmedFunds")
        XCTAssertTrue(funds.waitForExistence(timeout: 30))
        XCTAssertTrue(funds.label.contains("50,000"))
        app.swipeConfirmHandle()
        XCTAssertTrue(app.element("spedUp.title").waitForExistence(timeout: 30))
        let child = try node.waitForBroadcasts(count: 1)[0]
        XCTAssertEqual(Set(child.inputs), Set([receipt.outpoint, confirmed.outpoint]))
        XCTAssertEqual(child.outputs.count, 1)
        XCTAssertLessThan(child.outputs[0].sats, confirmed.sats)
        XCTAssertEqual(try node.outspend(receipt).spendingTxid, child.txid)
    }
}
