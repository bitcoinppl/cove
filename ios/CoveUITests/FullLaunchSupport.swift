import UIKit
import XCTest

/// Launching, onboarding, querying and waiting helpers the full-launch UI tests share
extension XCUIApplication {
    /// The test mnemonic every full-launch test funds and imports
    static let testMnemonic = (Array(repeating: "abandon", count: 11) + ["about"]).joined(separator: " ")

    /// BIP39's "legal winner" test vector, a second wallet for tests that need two of the user's own
    static let secondMnemonic = "legal winner thank year wave sausage worth useful legal winner thank yellow"

    /// Launches the app, relaunching once if the bootstrap watchdog fires on a cold simulator
    func launch(expecting readyElement: XCUIElement) {
        launch()

        guard waitForReadyOrStartupTimeout(readyElement) == .startupTimedOut else { return }

        terminate()
        launch()

        // xtask retries the test, or a cloud backup class's tests that didn't pass, on a clean
        // simulator when it sees this message
        if waitForReadyOrStartupTimeout(readyElement) == .startupTimedOut {
            XCTFail("App startup timed out on relaunch")
        }
    }

    private enum LaunchOutcome {
        case ready
        case startupTimedOut
        case unknown
    }

    private func waitForReadyOrStartupTimeout(_ readyElement: XCUIElement) -> LaunchOutcome {
        let startupTimedOut = staticText(containing: "App startup timed out")

        // the watchdog allows up to 20 seconds while a migration runs
        let deadline = Date().addingTimeInterval(30)
        while Date() < deadline {
            if readyElement.exists { return .ready }
            if startupTimedOut.exists { return .startupTimedOut }

            Thread.sleep(forTimeInterval: 0.5)
        }

        return .unknown
    }

    // MARK: - Onboarding

    /// Walks onboarding from the welcome screen to the choice of how the user stores bitcoin
    func startImportingExistingWallet() {
        // a tap right after launch can land while the welcome screen settles and do nothing
        let next = staticTexts.matching(NSPredicate(format: "label IN %@", ["Terms & Conditions", "Do you already have Bitcoin?"]))
        tapButton(startingWith: "Get Started", until: next.firstMatch)
        acceptTermsIfNeeded()
        tapButton(startingWith: "Yes, I have Bitcoin")

        let useAnotherWallet = button(startingWith: "Use another wallet")
        if useAnotherWallet.waitForExistence(timeout: 2) {
            useAnotherWallet.tap()
        }
    }

    /// Imports the test mnemonic as a hot wallet and lands on its wallet screen
    func importTestMnemonic() {
        startImportingExistingWallet()
        tapButton(startingWith: "Software wallet", until: button(startingWith: "Enter recovery words"))
        tapButton(startingWith: "Enter recovery words", until: button(startingWith: "12 words"))
        tapButton(startingWith: "12 words", until: navigationBars["Import Wallet"])
        enterTestMnemonicAndImport()

        XCTAssertTrue(staticTexts["Protect this wallet with Cloud Backup?"].waitForExistence(timeout: 20))
        buttons["Not Now"].tap()
        acceptTermsIfNeeded()

        // only native segwit is funded, but keep it if other address types are offered anyway
        let keepCurrent = button(startingWith: "Keep Current")
        if keepCurrent.waitForExistence(timeout: 5) {
            keepCurrent.tap()
        }

        XCTAssertTrue(element("selectedWallet.balance").waitForExistence(timeout: 30))
    }

    /// Types the test mnemonic into the open Import Wallet screen and taps Import
    func enterTestMnemonicAndImport() {
        for (index, word) in Self.testMnemonic.split(separator: " ").enumerated() {
            let field = textFields["hotWalletImport.word.\(index + 1)"]
            XCTAssertTrue(field.waitForExistence(timeout: 10))
            field.tap()
            field.typeText(word == "about" ? "abou" : "aba")
        }

        buttons["hotWalletImport.import"].tap()
    }

    func acceptTermsIfNeeded() {
        guard staticTexts["Terms & Conditions"].waitForExistence(timeout: 3) else { return }

        // a tap while the screen still slides in does nothing, and a box left unchecked keeps Agree
        // disabled, so each box is tapped until it reads as checked
        for identifier in [
            "onboarding.terms.check.backup",
            "onboarding.terms.check.legal",
            "onboarding.terms.check.financial",
            "onboarding.terms.check.recovery",
            "onboarding.terms.check.agreement",
        ] {
            let box = buttons[identifier]
            for _ in 0 ..< 3 where !box.isSelected {
                box.tap()
                _ = box.wait(for: \.isSelected, toEqual: true, timeout: 2)
            }

            XCTAssertTrue(box.isSelected, "terms: \(identifier) never checked")
        }

        let agree = buttons["onboarding.terms.agree"]
        waitUntil(agree, matches: NSPredicate(format: "enabled == true"), timeout: 5, "terms: Agree stayed disabled")
        agree.tap()
    }

    /// Walks Add Wallet from the sidebar to the 12-word import, enters the test mnemonic and
    /// lands on the new wallet
    func importTestMnemonicFromAddWallet() {
        openAddWalletWordsImport()
        enterTestMnemonicAndImport()
        waitForImportedWallet()
    }

    /// Walks Add Wallet from the sidebar to the 12-word import, scans `words` in through the QR
    /// seam and lands on the new wallet
    ///
    /// Scanning fills every word at once, so a phrase whose words the keyboard would autocomplete
    /// differently from the test mnemonic needs no typing; `qr` must be configured before launch
    func importFromAddWallet(scanning words: String, with qr: QrScript) throws {
        openAddWalletWordsImport()

        // the simulator's scanner shows its zoom button over the simulated camera
        let scanner = buttons["1x"]
        tapButton(named: "hotWalletImport.scanQr", until: scanner)
        try qr.show([words])
        XCTAssertTrue(scanner.waitForNonExistence(timeout: 15), "the scanner never took the recovery words")

        let lastWord = textFields["hotWalletImport.word.12"]
        let expected = String(words.split(separator: " ").last ?? "")
        waitUntil(lastWord, matches: NSPredicate(format: "value == %@", expected), timeout: 10, "the scan didn't fill the words")

        // the scanner can still cover the first tap after it fills the words
        let submit = buttons["hotWalletImport.import"]
        submit.tap()
        if !submit.waitForNonExistence(timeout: 5),
           lastWord.exists, lastWord.value as? String == expected,
           !alerts.firstMatch.exists, submit.isHittable, submit.isEnabled
        {
            submit.tap()
        }

        waitForImportedWallet()
    }

    /// Opens the wallet the sidebar lists as `name` and waits for its screen
    func selectWallet(named name: String) {
        tapButton(named: "app.sidebar.open")
        tapButton(named: name)
        waitForLabel(element("selectedWallet.title"), equalTo: name, timeout: 15)
        XCTAssertTrue(element("selectedWallet.balance").waitForExistence(timeout: 15))
    }

    /// The name of the wallet on screen
    var selectedWalletName: String {
        let title = element("selectedWallet.title")
        XCTAssertTrue(title.waitForExistence(timeout: 15), "no wallet is on screen")
        return title.label
    }

    private func openAddWalletWordsImport() {
        tapButton(named: "app.sidebar.open")
        tapButton(named: "Add Wallet")
        tapButton(startingWith: "On This Device", until: buttons["Import existing wallet"])
        tapButton(startingWith: "Import existing wallet", until: buttons["12 Words"])
        tapButton(startingWith: "12 Words", until: navigationBars["Import Wallet"])
    }

    private func waitForImportedWallet() {
        // keeps native segwit when the node shows activity on other address types too
        let keepCurrent = button(startingWith: "Keep Current")
        let balance = element("selectedWallet.balance")
        let deadline = Date().addingTimeInterval(30)
        while Date() < deadline, !keepCurrent.exists {
            if balance.exists, !keepCurrent.waitForExistence(timeout: 3) { return }

            Thread.sleep(forTimeInterval: 0.2)
        }

        XCTAssertTrue(keepCurrent.exists || balance.exists, "the import never reached the new wallet")
        if keepCurrent.exists {
            keepCurrent.tap()
            XCTAssertTrue(keepCurrent.waitForNonExistence(timeout: 10))
        }
    }

    // MARK: - Sending

    /// BIP173 test vector: the P2WPKH address of private key 1, which is not in the test wallet
    static let externalAddress = "tb1qw508d6qejxtdg4y5r3zarvary0c5xw7kxpjzsx"

    /// Opens Send from the wallet screen and enters the address
    func startSend(to address: String) {
        openSend()
        enterAddress(address)
    }

    /// Opens Send from the wallet screen and waits for its address field
    func openSend() {
        let send = buttons.matching(NSPredicate(format: "label == 'Send' OR label ENDSWITH ', Send'")).firstMatch
        XCTAssertTrue(send.waitForExistence(timeout: 10))
        send.tap()

        XCTAssertTrue(textViews["sendFlow.address"].waitForExistence(timeout: 15), "Send never opened")
    }

    /// Opens Send from the wallet screen and pastes `paymentRequest`, such as a BIP21 URI, into the
    /// address field from its edit menu
    ///
    /// Typing a URI doesn't work: the app parses the address field on every change, so once the
    /// address is complete it keeps only the address and moves to the amount before the rest of
    /// the URI arrives. The toolbar's Paste, which reads the pasteboard in code, left the field
    /// empty for text the test runner wrote, so this pastes with the text view's own Paste
    func startSend(pasting paymentRequest: String) {
        openSend()
        let field = focusAddress()

        // the host reads the pasteboard back, since a read here shows the paste prompt
        UIPasteboard.general.string = paymentRequest
        let onPasteboard = try? HardwareSignerControl().simulatorPasteboard(awaiting: paymentRequest)
        XCTAssertEqual(onPasteboard, paymentRequest, "the simulator pasteboard doesn't hold the text to paste")

        let paste = menuItems["Paste"]
        field.press(forDuration: 1.2)
        if !paste.waitForExistence(timeout: 5) {
            field.tap()
        }

        XCTAssertTrue(paste.waitForExistence(timeout: 5), "the address field's edit menu offers no Paste")
        paste.tap()
    }

    func enterAddress(_ address: String) {
        focusAddress().typeText(address)
    }

    @discardableResult
    private func focusAddress() -> XCUIElement {
        let field = textViews["sendFlow.address"]
        XCTAssertTrue(field.waitForExistence(timeout: 15))

        // the send screen can open with the amount focused, and the keyboard's toolbar then covers
        // the address field; that keyboard can rise a moment after the field shows, so give it time
        // to appear before checking whether the field is covered
        if keyboards.firstMatch.waitForExistence(timeout: 3), !field.isHittable {
            buttons["Done"].firstMatch.tap()
        }

        waitUntil(field, matches: NSPredicate(format: "hittable == true"), timeout: 5, "the address field is covered")
        field.tap()
        return field
    }

    func tapMax() {
        let amount = textFields["sendFlow.amount"]
        XCTAssertTrue(amount.waitForExistence(timeout: 10))
        amount.tap()

        let max = buttons["sendFlow.max"]
        XCTAssertTrue(max.waitForExistence(timeout: 10))
        max.tap()
    }

    func tapNext() {
        // Next shows once the address is valid and fee rates have loaded; Max drops the keyboard
        // that covers it, but a typed amount leaves it up
        let next = buttons["sendFlow.next"]
        XCTAssertTrue(next.waitForExistence(timeout: 60))
        if !next.isHittable, keyboards.count > 0 {
            buttons["Done"].firstMatch.tap()
        }

        waitUntil(next, matches: NSPredicate(format: "hittable == true"), timeout: 10, "Next is covered")
        next.tap()
    }

    /// Swipes the confirm screen's handle across, accepts the Sent alert and returns to the wallet
    func swipeToSend() {
        swipeConfirmHandle()

        let sent = alerts["Sent!"]
        XCTAssertTrue(sent.waitForExistence(timeout: 30), "the send was not broadcast")
        sent.buttons["OK"].tap()

        XCTAssertTrue(element("selectedWallet.balance").waitForExistence(timeout: 15))
    }

    /// Scrolls the confirm screen's swipe handle fully into view, checks it sits at the bottom,
    /// then drags it from its leading edge all the way across
    func swipeConfirmHandle() {
        let swipe = element("sendFlowConfirm.swipeToSend")
        XCTAssertTrue(swipe.waitForExistence(timeout: 30), "the send didn't reach the confirm screen")

        // the control scrolls with the details, so small screens and large text need it scrolled in;
        // hittable only means its center shows, so scroll until the whole control is on screen
        let window = windows.firstMatch
        for _ in 0 ..< 5 where !(swipe.isHittable && window.frame.contains(swipe.frame)) {
            swipeUp()
        }

        XCTAssertTrue(swipe.isHittable, "the swipe to send control never scrolled into view")
        XCTAssertTrue(window.frame.contains(swipe.frame), "the swipe to send control is cut off at \(swipe.frame)")

        // whether the details fit or scroll, the control ends 8pt above the home indicator's
        // 34pt inset, so a bigger gap means extra padding or an inset such as the amount
        // screen's keyboard lifted it
        let bottomGap = window.frame.maxY - swipe.frame.maxY
        XCTAssertTrue(
            (0 ... 50).contains(bottomGap),
            "expected the swipe to send control at the bottom of the screen, it ends \(bottomGap)pt above it"
        )

        // drag the handle from the leading edge all the way across
        let frame = swipe.frame
        let start = swipe.coordinate(withNormalizedOffset: CGVector(dx: frame.height / 2 / frame.width, dy: 0.5))
        let end = swipe.coordinate(withNormalizedOffset: CGVector(dx: 0.99, dy: 0.5))
        start.press(forDuration: 0.2, thenDragTo: end, withVelocity: .slow, thenHoldForDuration: 0.2)
    }

    // MARK: - Amounts

    /// Waits for the balance, then for the initial scan to finish
    ///
    /// The scan can publish the full balance while it still checks unused addresses, and coin control
    /// and Send refuse to open until it finishes. The wallet shows "Checking wallet history" until then
    func assertBalance(sats: UInt64, timeout: TimeInterval) {
        let balance = element("selectedWallet.balance")
        XCTAssertTrue(balance.waitForExistence(timeout: 15))
        waitForAmount(balance, sats: sats, timeout: timeout)

        let checkingHistory = staticTexts["Checking wallet history"]
        XCTAssertTrue(checkingHistory.waitForNonExistence(timeout: timeout), "the initial scan didn't finish")
    }

    // MARK: - App lock

    /// Turns on the app PIN from Settings, then returns to the selected wallet
    func enablePin(_ pin: String) {
        tapButton(named: "app.sidebar.open")
        tapButton(named: "Settings")
        XCTAssertTrue(navigationBars["Settings"].waitForExistence(timeout: 10))

        // the row is a switch wrapping the control itself, which is what takes the tap
        let pinToggle = ScreenReachability(app: self)
            .assertReachable(switches.matching(identifier: "Enable PIN"), "settings: Enable PIN", needsHit: true)
        pinToggle.switches.firstMatch.tap()
        XCTAssertTrue(staticTexts["Enter New PIN"].waitForExistence(timeout: 10))
        enterPin(pin)
        XCTAssertTrue(staticTexts["Confirm New PIN"].waitForExistence(timeout: 5))
        enterPin(pin)
        XCTAssertTrue(navigationBars["Settings"].waitForExistence(timeout: 10))
        XCTAssertEqual(pinToggle.value as? String, "1", "the PIN was not saved")

        goBack()
        XCTAssertTrue(element("selectedWallet.balance").waitForExistence(timeout: 10))
    }

    /// Turns on the decoy PIN from Settings, which needs the app PIN, then returns to the selected wallet
    func enableDecoyPin(_ pin: String) {
        tapButton(named: "app.sidebar.open")
        tapButton(named: "Settings")
        XCTAssertTrue(navigationBars["Settings"].waitForExistence(timeout: 10))

        // Settings builds a row only once it is near the screen, and this one starts below it
        let toggles = switches.matching(identifier: "Enable Decoy PIN")
        for _ in 0 ..< 6 where !toggles.firstMatch.waitForExistence(timeout: 2) {
            swipeUp(velocity: .slow)
        }

        let toggle = ScreenReachability(app: self)
            .assertReachable(toggles, "settings: Enable Decoy PIN", needsHit: true)
        toggle.switches.firstMatch.tap()
        tapButton(named: "Yes, Enable Decoy PIN")
        XCTAssertTrue(staticTexts["Enter Decoy PIN"].waitForExistence(timeout: 10))
        enterPin(pin)
        XCTAssertTrue(staticTexts["Confirm Decoy PIN"].waitForExistence(timeout: 5))
        enterPin(pin)
        XCTAssertTrue(navigationBars["Settings"].waitForExistence(timeout: 10))
        XCTAssertEqual(toggle.value as? String, "1", "the decoy PIN was not saved")

        goBack()
        XCTAssertTrue(element("selectedWallet.balance").waitForExistence(timeout: 10))
    }

    /// Goes to the Home Screen for longer than the foreground grace, so coming back needs the PIN
    func leaveUntilItLocks() {
        XCUIDevice.shared.press(.home)
        let left = NSPredicate { _, _ in self.state != .runningForeground }
        let leftForeground = XCTNSPredicateExpectation(predicate: left, object: nil)
        XCTAssertEqual(XCTWaiter.wait(for: [leftForeground], timeout: 10), .completed, "the app never left the foreground")
        Thread.sleep(forTimeInterval: 4)
    }

    /// Enters the PIN on the prompt a secret asks for
    func verifyIdentity(_ pin: String) {
        let prompt = staticTexts["Enter Cove PIN"]
        XCTAssertTrue(prompt.waitForExistence(timeout: 10), "the PIN prompt never showed")
        enterPin(pin)
        XCTAssertTrue(prompt.waitForNonExistence(timeout: 10), "the PIN was not accepted")
    }

    /// Types a PIN on the number pad that is on screen, checking each digit lands
    ///
    /// On CI the simulator can take a synthesized tap as the start of a system gesture and cancel
    /// it, so the key shows the press but no digit is entered and the PIN comes out a digit short.
    /// Each entered digit fills a box with a dot, so a key is tapped again while the count of
    /// filled boxes stays the same. The last digit submits the PIN, which empties the boxes or
    /// replaces the pad, and that is a change too
    func enterPin(_ pin: String) {
        let filledBoxes = staticTexts.matching(NSPredicate(format: "label == %@", "●"))

        for (index, digit) in pin.enumerated() {
            let key = buttons[String(digit)]
            XCTAssertTrue(key.waitForExistence(timeout: 5), "number pad key \(digit) is missing")

            let before = filledBoxes.count
            let changed = NSPredicate { _, _ in filledBoxes.count != before }

            // the wait is long because a busy CI runner can take seconds to draw the dot, and a
            // tap repeated after a slow draw would enter the digit twice; the count is read again
            // right before a retry, since reading it waits on the app's main thread, which shows
            // a late dot. A tap delivered more than five seconds late can still land between that
            // read and the retry and enter the digit twice; the dot checks below then fail the
            // test, which is rare enough not to warrant more machinery
            for attempt in 0 ..< 3 {
                if attempt > 0, filledBoxes.count != before { break }

                key.tap()
                let landed = XCTNSPredicateExpectation(predicate: changed, object: nil)
                if XCTWaiter.wait(for: [landed], timeout: 5) == .completed { break }
            }

            let after = filledBoxes.count
            XCTAssertNotEqual(after, before, "PIN digit \(index + 1) never registered")

            // a digit entered twice shows as an extra dot, which would otherwise submit a wrong PIN
            // with no hint why; the last digit fills the pad and submission empties it, so a dot
            // left after that is a repeat landing on the emptied pad
            let expected = index < pin.count - 1 ? [before + 1] : [before + 1, 0]
            XCTAssertTrue(expected.contains(after), "PIN digit \(index + 1) was entered more than once")
        }
    }

    // MARK: - Queries

    /// The combined details row and its amount share an identifier
    var networkFeeRow: XCUIElement {
        descendants(matching: .any)
            .matching(identifier: "transactionDetails.networkFee")
            .matching(NSPredicate(format: "label CONTAINS %@", "Network Fee"))
            .firstMatch
    }

    func element(_ identifier: String) -> XCUIElement {
        descendants(matching: .any)[identifier].firstMatch
    }

    func button(startingWith labelPrefix: String) -> XCUIElement {
        buttons.matching(NSPredicate(format: "label BEGINSWITH %@", labelPrefix)).firstMatch
    }

    func staticText(containing text: String) -> XCUIElement {
        staticTexts.matching(NSPredicate(format: "label CONTAINS %@", text)).firstMatch
    }

    func tapButton(named name: String) {
        let button = buttons[name]
        XCTAssertTrue(button.waitForExistence(timeout: 10), "Timed out waiting for button '\(name)'")
        button.tap()
    }

    func tapButton(startingWith labelPrefix: String) {
        let button = button(startingWith: labelPrefix)
        XCTAssertTrue(button.waitForExistence(timeout: 10), "Timed out waiting for button starting with '\(labelPrefix)'")
        button.tap()
    }

    func tapButton(startingWith labelPrefix: String, until target: XCUIElement) {
        tap(button(startingWith: labelPrefix), until: target, described: "the button starting with '\(labelPrefix)'")
    }

    func tapButton(named name: String, until target: XCUIElement) {
        tap(buttons[name], until: target, described: "button '\(name)'")
    }

    /// Taps a text, such as a settings row's title, again until `target` shows
    func tapStaticText(_ label: String, until target: XCUIElement) {
        tap(staticTexts[label].firstMatch, until: target, described: "text '\(label)'")
    }

    /// On CI a tap can land while the screen settles, a menu animates in, or a system banner
    /// passes over the button and do nothing, so tap again while the button is still showing
    private func tap(_ button: XCUIElement, until target: XCUIElement, described description: String) {
        XCTAssertTrue(button.waitForExistence(timeout: 10), "Timed out waiting for \(description)")

        for _ in 0 ..< 3 {
            if button.exists, button.isHittable {
                button.tap()
            } else if button.exists, !button.frame.isEmpty {
                // a layer drawn over a button, as on Add Wallet in the cloud backup host, can make
                // XCUITest report it unhittable though a tap at its center lands
                button.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.5)).tap()
            }

            if target.waitForExistence(timeout: 5) { return }
        }

        XCTFail("Tapping \(description) never showed \(target)")
    }

    func goBack() {
        navigationBars.buttons.element(boundBy: 0).tap()
    }
}

// MARK: - Typing

extension XCUIElement {
    /// Whether this field holds the keyboard focus, so typed text reaches it
    var hasKeyboardFocus: Bool {
        (value(forKey: "hasKeyboardFocus") as? Bool) ?? false
    }

    /// Types into a field the caller has tapped, tapping it again while it still lacks the
    /// keyboard focus
    ///
    /// On CI a tap can land while the screen settles and leave the field unfocused, and
    /// `typeText` then retries without tapping, failing with "Neither element nor any descendant
    /// has keyboard focus"
    func typeTextOnceFocused(_ text: String) {
        waitForKeyboardFocus()
        typeText(text)
    }

    /// Types into a field the caller has tapped one key at a time, letting the field settle
    /// after each key
    ///
    /// Fields the app reformats as you type, such as the send amount, write their formatted
    /// text back a moment after each key; typing at full XCUITest speed on a slow CI simulator
    /// lands the next key before that write, which then replaces it
    func typeTextKeyByKey(_ text: String) {
        waitForKeyboardFocus()

        for key in text {
            typeText(String(key))
            waitForValueToSettle()
        }
    }

    private func waitForKeyboardFocus() {
        for _ in 0 ..< 3 where !hasKeyboardFocus {
            if wait(for: \.hasKeyboardFocus, toEqual: true, timeout: 2) { break }

            tap()
        }

        XCTAssertTrue(hasKeyboardFocus, "\(self) never took the keyboard focus")
    }

    /// Waits until the value reads the same twice in a row, or gives up after a few seconds
    private func waitForValueToSettle() {
        let deadline = Date().addingTimeInterval(3)
        var previous = value as? String

        while Date() < deadline {
            Thread.sleep(forTimeInterval: 0.2)
            let current = value as? String
            if current == previous { return }

            previous = current
        }
    }
}

// MARK: - Waiting

func waitForLabel(_ element: XCUIElement, equalTo label: String, timeout: TimeInterval) {
    waitUntil(element, matches: NSPredicate(format: "label == %@", label), timeout: timeout, "expected label '\(label)'")
}

func waitUntil(_ element: XCUIElement, matches predicate: NSPredicate, timeout: TimeInterval, _ message: String) {
    let expectation = XCTNSPredicateExpectation(predicate: predicate, object: element)
    let result = XCTWaiter().wait(for: [expectation], timeout: timeout)
    let current = element.exists ? "label '\(element.label)', value '\(element.value ?? "nil")'" : "missing"
    XCTAssertEqual(result, .completed, "\(message), got \(current)")
}

/// Waits for the element to show the amount, in whichever unit the wallet displays
func waitForAmount(_ element: XCUIElement, sats: UInt64, timeout: TimeInterval) {
    let deadline = Date().addingTimeInterval(timeout)
    while Date() < deadline {
        if element.exists, satsFromAmountLabel(element.label) == sats { return }

        Thread.sleep(forTimeInterval: 0.5)
    }

    let current = element.exists ? "'\(element.label)'" : "missing"
    XCTFail("expected \(sats) sats, got \(current)")
}

/// Parses an amount label such as `190,000 SATS` or `0.0019 BTC` into sats
func satsFromAmountLabel(_ label: String) -> UInt64? {
    let parts = label.replacingOccurrences(of: ",", with: "").split(separator: " ")
    guard parts.count == 2, let value = Decimal(string: String(parts[0]), locale: Locale(identifier: "en_US_POSIX")) else {
        return nil
    }

    let sats: Decimal
    switch parts[1] {
    case "SATS": sats = value
    case "BTC": sats = value * 100_000_000
    default: return nil
    }

    let whole = NSDecimalNumber(decimal: sats).uint64Value
    return Decimal(whole) == sats ? whole : nil
}

/// Parses every amount in a label, such as `+ up to 141 sats with Payjoin` or `up to 0.0002 btc`,
/// into sats, in the order the label names them
///
/// The send flow writes its units in lowercase, so the unit is matched in any case
func satsAmounts(in label: String) -> [UInt64] {
    let amount = #/(\d[\d,]*(?:\.\d+)?) (sats|btc)\b/#.ignoresCase()
    return label.matches(of: amount).compactMap { match in
        satsFromAmountLabel("\(match.1) \(match.2.uppercased())")
    }
}
