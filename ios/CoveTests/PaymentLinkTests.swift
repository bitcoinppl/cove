@testable import Cove
import CoveCore
import XCTest

final class PaymentLinkTests: XCTestCase {
    private let address = "bc1q00000002ltfnxz6lt9g655akfz0lm6k9wva2rm"

    func testPaymentLinksPreserveDestinationAndAmount() throws {
        let types = try XCTUnwrap(Bundle.main.infoDictionary?["CFBundleURLTypes"] as? [[String: Any]])
        let schemes = types.flatMap { $0["CFBundleURLSchemes"] as? [String] ?? [] }

        for scheme in ["bitcoin", "cove"] {
            XCTAssertTrue(schemes.contains(scheme))
            let url = try XCTUnwrap(URL(string: "\(scheme):\(address)?amount=0.00012345&label=Lunch%20order"))
            let payment = try XCTUnwrap(AddressWithNetwork.paymentRequest(from: url))

            XCTAssertEqual(payment.address().unformatted(), address)
            XCTAssertEqual(payment.amount()?.asSats(), 12345)
        }
    }

    func testInvalidPaymentIsNotAFileOrAnotherLink() throws {
        let invalid = try XCTUnwrap(URL(string: "cove:\(address)?amount=oops"))
        let file = try XCTUnwrap(URL(string: "file:///request.txt"))

        XCTAssertThrowsError(try AddressWithNetwork.paymentRequest(from: invalid))
        XCTAssertNil(try AddressWithNetwork.paymentRequest(from: file))
    }
}
