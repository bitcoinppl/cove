//
//  SignedTransactionOrPsbt+Ext.swift
//  Cove
//
//  Created by Praveen Perera on 1/22/26.
//

import CoveCore
import Foundation

extension SignedTransactionOrPsbt {
    static func tryFromNfcMessage(nfcMessage: NfcMessage) throws -> SignedTransactionOrPsbt {
        try signedTransactionOrPsbtTryFromNfcMessage(nfcMessage: nfcMessage)
    }

    static func tryParse(input: String) throws -> SignedTransactionOrPsbt {
        try signedTransactionOrPsbtTryParse(input: input)
    }

    static func tryFromBytes(data: Data) throws -> SignedTransactionOrPsbt {
        try signedTransactionOrPsbtTryFromBytes(data: data)
    }

    /// The confirm route for this signed version of the draft in `record`
    func sendConfirmRoute(record: UnsignedTransactionRecord) -> Route {
        switch self {
        case let .transaction(transaction):
            RouteFactory().sendConfirmSignedTransaction(
                id: record.walletId(),
                details: record.confirmDetails(),
                transaction: transaction,
                feeBump: record.feeBump()
            )
        case let .signedPsbt(psbt):
            RouteFactory().sendConfirmSignedPsbt(
                id: record.walletId(),
                details: record.confirmDetails(),
                psbt: psbt,
                feeBump: record.feeBump()
            )
        }
    }
}
