import CoreImage
@testable import Cove
import XCTest

final class ScannerPayloadTests: XCTestCase {
    func testMissingTextUsesOnlyDecodableBinaryData() throws {
        let descriptor = try XCTUnwrap(CIQRCodeDescriptor(
            payload: Data([0x40, 0x1F, 0xF0]), symbolVersion: 1, maskPattern: 0, errorCorrectionLevel: .levelL
        ))

        XCTAssertEqual(ScanResultData(text: nil, descriptor: descriptor), .data(Data([0xFF])))
        XCTAssertEqual(ScanResultData(text: "test", descriptor: descriptor), .string("test"))
        XCTAssertNil(ScanResultData(text: "", descriptor: nil))
    }

    func testRejectsTruncatedAndUnsupportedPayloads() {
        let decoder = BinaryDecoder()
        for bytes: [UInt8] in [[], [0x40], [0x40, 0x2F, 0xF0], [0x20, 0x1F, 0xF0]] {
            XCTAssertNil(decoder.decodeQRErrorCorrectedBytes(Data(bytes), symbolVersion: 1))
        }

        XCTAssertNil(decoder.decodeQRErrorCorrectedBytes(Data([0x40, 0x00]), symbolVersion: 10))
        XCTAssertNil(decoder.decodeQRErrorCorrectedBytes(Data([0x40, 0x1F, 0xF0]), symbolVersion: 41))
        XCTAssertNil(ScanResultData(text: nil, descriptor: nil))
    }

    func testReadsBinaryCodesWithBothLengthWidths() {
        let decoder = BinaryDecoder()
        let expected = Data([0xFF, 0x00])
        XCTAssertEqual(decoder.decodeQRErrorCorrectedBytes(Data([0x40, 0x2F, 0xF0, 0x00]), symbolVersion: 9), expected)
        XCTAssertEqual(decoder.decodeQRErrorCorrectedBytes(Data([0x40, 0x00, 0x2F, 0xF0, 0x00]), symbolVersion: 10), expected)
    }
}
