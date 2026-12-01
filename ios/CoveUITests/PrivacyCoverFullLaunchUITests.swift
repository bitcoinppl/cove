import XCTest

/// Checks the privacy cover goes over a sheet a screen presents whenever the app goes inactive, and
/// comes down once the app is back
///
/// With no app lock set up nothing dismisses the sheet on the way out, so the cover is all that
/// keeps it out of the app switcher. A cover presented as a `.fullScreenCover` waited behind a sheet
/// a screen presented, such as Receive, and never showed. Pulling Notification Center down makes
/// the app inactive, and hides the app from the screen while it is up, so the test checks the cover
/// is in the tree and spans the app's window then, at the scale iOS 26 shrinks the app to. Once
/// the app is back it also reads the screen, since a cover fading out stays on it after it leaves
/// the tree, and taps Copy Address, since a button XCUITest calls hittable can still sit under a
/// layer that takes the tap. The screen check needs Receive lighter than the cover's black, so the
/// test switches the simulator to light mode, which other tests leave dark. Needs the fake node and
/// the hardware signer host, which `xtask ios-ui` (`just ios-ui-background`) starts for every run
final class PrivacyCoverFullLaunchUITests: XCTestCase {
    private static let esploraUrl = UITestHostPorts.esploraUrl

    /// Points near the edges of the Receive sheet, clear of its QR code and its card, where the
    /// sheet's own background shows
    private static let sheetBackground = [
        CGPoint(x: 0.03, y: 0.5),
        CGPoint(x: 0.97, y: 0.5),
        CGPoint(x: 0.5, y: 0.97),
    ]

    private var app: XCUIApplication!
    private var springboard: XCUIApplication!
    private var signer: HardwareSignerControl!

    override func setUp() {
        super.setUp()
        continueAfterFailure = false

        app = XCUIApplication()
        springboard = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        signer = HardwareSignerControl()
        app.launchEnvironment["COVE_UI_TEST_ESPLORA_URL"] = Self.esploraUrl
    }

    /// Receive, which the wallet screen presents, is covered while Notification Center is down, and
    /// shows again with nothing over it once the app is back
    func testThePrivacyCoverGoesOverReceiveWhileNotificationCenterIsDown() throws {
        try signer.setSimulatorAppearance(dark: false)
        app.launch(expecting: app.staticTexts["Welcome to Cove"])
        app.importTestMnemonic()
        app.openReceive()

        let copy = app.buttons["Copy Address"]
        let cover = app.otherElements["privacy.cover"]
        XCTAssertTrue(copy.waitForExistence(timeout: 10), "Receive never came up")
        XCTAssertFalse(cover.exists, "the privacy cover was up before leaving the app")

        // read before the cover's window exists, so the frame is the app's own window's
        let appFrame = app.windows.firstMatch.frame
        let uncovered = Self.sheetBackground.map(ScreenColor.read(at:))
        for (point, color) in zip(Self.sheetBackground, uncovered) {
            XCTAssertFalse(color.isBlack, "Receive is black at \(point), so the screen can't tell it from the cover")
        }

        pullDownNotificationCenter()
        XCTAssertTrue(cover.waitForExistence(timeout: 5), "the privacy cover never covered Receive")
        XCTAssertTrue(
            Self.spansWhole(appFrame, cover.frame),
            "the privacy cover left part of the app uncovered: \(cover.frame) over \(appFrame)"
        )

        closeNotificationCenter()
        XCTAssertTrue(cover.waitForNonExistence(timeout: 5), "the privacy cover stayed up after returning")
        assertScreen(shows: uncovered)

        // Copy Address closes Receive, so only a tap that lands closes it
        copy.tap()
        XCTAssertTrue(copy.waitForNonExistence(timeout: 10), "something stayed up over Receive and took the tap")
    }

    /// Whether `frame` is `window` itself, or on iOS 26 also `window` at one uniform scale about its
    /// origin
    ///
    /// iOS 26 shrinks the app behind Notification Center and reports the cover's frame at that
    /// scale, a third of the window on an iPhone 17, while iOS 27 reports the window's own frame, so
    /// only iOS 26 may report a smaller cover; a cover inside a sheet or the safe area starts below
    /// the window's origin or has another shape on either
    private static func spansWhole(_ window: CGRect, _ frame: CGRect) -> Bool {
        guard window.width > 0, window.height > 0, frame.width > 0, frame.height > 0 else { return false }

        let atOrigin = abs(frame.minX - window.minX) < 1 && abs(frame.minY - window.minY) < 1
        guard atOrigin else { return false }

        let fullSize = abs(frame.width - window.width) < 1 && abs(frame.height - window.height) < 1
        if fullSize { return true }
        guard ProcessInfo.processInfo.operatingSystemVersion.majorVersion < 27 else { return false }

        let tolerance = 0.01
        let widthScale = frame.width / window.width
        let heightScale = frame.height / window.height

        return widthScale < 1 && abs(widthScale - heightScale) < tolerance
    }

    // MARK: - Steps

    /// Waits for the screen to show the given colors at the sheet's background points again, which it
    /// does once the cover has faded out
    private func assertScreen(shows expected: [ScreenColor]) {
        let deadline = Date().addingTimeInterval(5)
        var shown = Self.sheetBackground.map(ScreenColor.read(at:))
        while !zip(shown, expected).allSatisfy({ $0.matches($1) }), Date() < deadline {
            Thread.sleep(forTimeInterval: 0.25)
            shown = Self.sheetBackground.map(ScreenColor.read(at:))
        }

        for (point, (color, wanted)) in zip(Self.sheetBackground, zip(shown, expected)) {
            XCTAssertTrue(color.matches(wanted), "the screen shows \(color) at \(point) after returning, not Receive's \(wanted)")
        }
    }

    /// Pulls Notification Center down from the top edge, which makes the app inactive
    private func pullDownNotificationCenter() {
        let topEdge = springboard.coordinate(withNormalizedOffset: CGVector(dx: 0.25, dy: 0.002))
        let middle = springboard.coordinate(withNormalizedOffset: CGVector(dx: 0.25, dy: 0.7))
        topEdge.press(forDuration: 0.05, thenDragTo: middle)
    }

    /// Pushes Notification Center back up from the bottom edge and waits for the app to come back
    private func closeNotificationCenter() {
        let bottomEdge = springboard.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.995))
        let upper = springboard.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.2))
        bottomEdge.press(forDuration: 0.05, thenDragTo: upper)
        XCTAssertTrue(app.wait(for: .runningForeground, timeout: 10), "the app never came back")
    }
}
