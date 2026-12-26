import Foundation

public class BinaryDecoder {
    func decodeQRErrorCorrectedBytes(_ payload: Data, symbolVersion: Int) -> Data? {
        let lengthBytes: Int
        switch symbolVersion {
        case 1 ... 9: lengthBytes = 1
        case 10 ... 40: lengthBytes = 2
        default: return nil
        }

        // the four-bit byte mode indicator leaves each following byte split across two octets
        guard payload.count > lengthBytes, let first = payload.first, first >> 4 == 0b0100 else { return nil }

        func byte(at offset: Int) -> UInt8 {
            let index = payload.startIndex + offset
            return (payload[index] << 4) | (payload[index + 1] >> 4)
        }

        let count = (0 ..< lengthBytes).reduce(0) { ($0 << 8) | Int(byte(at: $1)) }
        guard count > 0, count <= payload.count - lengthBytes - 1 else { return nil }

        return Data((lengthBytes ..< lengthBytes + count).map(byte(at:)))
    }
}
