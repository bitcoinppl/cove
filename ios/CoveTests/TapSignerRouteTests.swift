import CoveCore
import XCTest

final class TapSignerRouteTests: XCTestCase {
    func testNavigationSetDistinguishesScreensAndDeduplicatesEqualRoutes() {
        let card = tapSignerPreviewNew(preview: true)
        let routes: Set<TapSignerRoute> = [.initSelect(card), .initAdvanced(card), .initSelect(card)]

        XCTAssertEqual(routes.count, 2)
        XCTAssertTrue(routes.contains(.initSelect(card)))
    }
}
