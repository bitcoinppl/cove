@testable import Cove
import CoveCore
import XCTest

/// Generated UniFFI errors default `localizedDescription` to a reflection dump such as
/// `CoveCore.AuthManagerError.DecoySet(...)`, and `uniffi_error_text.swift` routes it to the Rust text
final class UniffiErrorTextTests: XCTestCase {
    func testPayjoinConflictWarnings() {
        XCTAssertEqual(
            PaymentFailure(WalletManagerError.PayjoinCurrentUnresolved).earlierMessage,
            "An earlier payment may still complete. Do not send it again. Check your transaction history."
        )
        XCTAssertEqual(
            PaymentFailure(WalletManagerError.PayjoinCurrentInputsSpent).earlierMessage,
            "Another confirmed transaction spent funds for an earlier payment. Check your transaction history."
        )
        XCTAssertEqual(
            PaymentFailure(WalletManagerError.PayjoinCurrentRecorded).localizedMessage,
            "Your wallet recorded this payment. Do not send it again. Check your transaction history."
        )
        XCTAssertEqual(
            PaymentFailure(WalletManagerError.PayjoinRecorded).localizedMessage,
            "This payment was not sent. Your wallet recorded an earlier payment. Check your transaction history before you pay again."
        )
        XCTAssertEqual(
            PaymentFailure(WalletManagerError.PayjoinUnresolved).localizedMessage,
            "This payment was not sent. An earlier payment may still complete. Do not send that earlier payment again. Check your transaction history."
        )
        XCTAssertEqual(
            PaymentFailure(WalletManagerError.PayjoinInputsSpent).localizedMessage,
            "This payment was not sent. Another confirmed transaction spent funds for an earlier payment. Check your transaction history."
        )
        XCTAssertEqual(
            PaymentFailure(WalletManagerError.PayjoinCurrentInputsSpent).localizedMessage,
            "Another confirmed transaction spent funds needed for a payment. Check your transaction history."
        )
        XCTAssertEqual(
            PaymentFailure(WalletManagerError.PayjoinCurrentUnresolved).localizedMessage,
            "The original payment may still complete. Do not send it again. Check your transaction history."
        )
        XCTAssertEqual(
            SendFlowErrorAlert.payjoinUnresolved.localizedMessage,
            "The original payment may still complete. Do not send it again. Check your transaction history."
        )
        XCTAssertEqual(
            SendFlowErrorAlert.payjoinInputsSpent.localizedMessage,
            "Another confirmed transaction spent funds needed for a payment. Check your transaction history."
        )
    }

    func testPayjoinCancellationWarningIsDistinctFromRecoveryFailure() {
        XCTAssertEqual(
            SendFlowErrorAlert.payjoinCancellationNotSaved.localizedMessage,
            "Could not save your cancellation. The payment may still complete if you restart the app."
        )
        XCTAssertEqual(
            SendFlowErrorAlert.recoveryStateNotSaved.localizedMessage,
            "Failed to persist recovery state. Please restart the app."
        )
    }

    func testBackupExportAndVerificationMessages() {
        XCTAssertEqual(
            BackupError.localizedMessage(for: BackupError.PasswordTooShort),
            "Password must be at least 20 characters."
        )
        XCTAssertEqual(
            BackupError.localizedMessage(for: BackupError.Gather("private wallet data")),
            "Cove could not complete this backup operation. Review it and try again."
        )
        XCTAssertEqual(
            BackupError.localizedMessage(for: BackupError.Truncated),
            "The backup file is incomplete. Select the original backup and try again."
        )

        let fileError = NSError(domain: "test", code: 1, userInfo: [NSLocalizedDescriptionKey: "Cannot read file"])
        XCTAssertEqual(BackupError.localizedMessage(for: fileError), "Cannot read file")
        XCTAssertEqual(
            safeBackupImportErrorMessage(fileError),
            "Cove could not import this backup. Check the file and password, then try again."
        )
    }

    func testBackupImportPreservesRecoveryInstructionsWithoutWalletDetails() {
        XCTAssertEqual(
            safeBackupImportErrorMessage(BackupError.ImportApprovalUsed),
            "This import review has expired. Review the backup again and try again."
        )
        XCTAssertEqual(
            safeBackupImportErrorMessage(BackupError.ImportApprovalRequired("private wallet ID")),
            "This import needs approval before existing wallet data can be removed. Review the backup again and try again."
        )
        XCTAssertEqual(
            safeBackupImportErrorMessage(BackupError.ImportApprovalStale("private wallet ID")),
            "The existing wallet data changed while the import was waiting for approval. Review the backup again and try again."
        )
        XCTAssertEqual(
            safeBackupImportErrorMessage(BackupError.WalletIdOccupied("private wallet ID")),
            "A wallet changed while the import was waiting. Review the backup again and try again."
        )
        XCTAssertEqual(
            safeBackupImportErrorMessage(BackupError.InvalidWalletId("private wallet ID")),
            "The backup contains an invalid wallet record and cannot be imported."
        )
    }

    func testStructuredErrorShowsItsRustDisplayText() {
        let error: Error = AuthManagerError.DecoySet(.SameAsCurrentPin)

        XCTAssertEqual(
            error.localizedDescription,
            "Unable to set the decoy PIN, because it is the same as your current PIN"
        )
    }

    /// Regression for #923, where the hardware import alert showed the enum dump
    func testNestedErrorShowsTheInnerReason() {
        let error: Error = WalletError.ParseXpubError(
            .InvalidDescriptor(.InvalidDescriptor("no supported wallet export format matched"))
        )

        let message = error.localizedDescription

        XCTAssertFalse(message.contains("CoveCore."), "alert shows the raw enum: \(message)")
        XCTAssertTrue(message.contains("no supported wallet export format matched"), message)
    }

    func testFlatErrorShowsItsMessage() {
        let error: Error = DiagnosticsError.Submit(message: "Failed to submit diagnostics report: offline")

        XCTAssertEqual(error.localizedDescription, "Failed to submit diagnostics report: offline")
        XCTAssertEqual("\(error)", "Failed to submit diagnostics report: offline")
    }
}
