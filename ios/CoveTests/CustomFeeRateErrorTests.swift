@testable import Cove
import XCTest

final class CustomFeeRateErrorTests: XCTestCase {
    func testTopLevelInsufficientFundsIsTooHighCustomFeeError() {
        XCTAssertTrue(isTooHighCustomFeeError(SendFlowError.InsufficientFunds))
    }

    func testWalletFailureIsNotTooHighCustomFeeError() {
        XCTAssertFalse(isTooHighCustomFeeError(SendFlowError.WalletManager))
    }

    func testOtherWalletErrorsAreNotTooHighCustomFeeErrors() {
        let error = SendFlowError.LockedOutputsSelected

        XCTAssertFalse(isTooHighCustomFeeError(error))
    }
}
