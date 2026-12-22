import SwiftUI

/// Acts on what a link, file, QR code or NFC tag holds
///
/// Each entry point turns its request away while the app is locked, and nothing keeps it for after
/// the unlock
@Observable final class ScanManager {
    static let shared = ScanManager()

    var app: AppManager {
        AppManager.shared
    }

    /// The latest scanned address, so an older address's alert never replaces a newer one's
    @ObservationIgnored private var latestAddressScan = UUID()

    /// The latest work a request left running when its entry point returned, so tests can wait for it
    @ObservationIgnored private(set) var startedWork: Task<Void, Never>?

    /// The session a request may act in, or nil when the app lock turns the request away
    @MainActor
    func admitRequest() -> UnlockedSession? {
        guard let session = UnlockedSession(AuthManager.shared) else {
            Log.info("Ignored an external request because the app is locked")
            return nil
        }

        return session
    }

    @MainActor
    func handleMultiFormat(_ multiFormat: MultiFormat) {
        guard let session = admitRequest() else { return }

        do {
            try handleRecognizedMultiFormat(multiFormat, in: session)
        } catch {
            handleMultiFormatError(error)
        }
    }

    @MainActor
    private func handleRecognizedMultiFormat(_ multiFormat: MultiFormat, in session: UnlockedSession) throws {
        switch multiFormat {
        case let .mnemonic(mnemonic):
            importHotWallet(mnemonic.words())
        case let .hardwareExport(export):
            importColdWallet(export, in: session)
        case let .address(addressWithNetwork):
            handleAddress(addressWithNetwork, in: session)
        case let .transaction(transaction):
            handleTransaction(transaction)
        case let .signedPsbt(psbt):
            handleSignedPsbt(psbt)
        case let .tapSignerUnused(tapSigner):
            app.alertState = .init(.uninitializedTapSigner(tapSigner: tapSigner))
        case let .tapSignerReady(tapSigner):
            handleReadyTapSigner(tapSigner)
        case let .bip329Labels(labels):
            try importLabels(labels)
        case let .keyTeleportReceiver(packet):
            handleKeyTeleportReceiver(packet)
        case let .keyTeleportSender(packet):
            handleKeyTeleportSender(packet)
        }
    }

    @MainActor
    private func handleReadyTapSigner(_ tapSigner: TapSigner) {
        if let wallet = app.findTapSignerWallet(tapSigner) {
            app.alertState = .init(.tapSignerWalletFound(walletId: wallet.id))
        } else {
            app.alertState = .init(.initializedTapSigner(tapSigner: tapSigner))
        }
    }

    @MainActor
    private func importLabels(_ labels: Bip329Labels) throws {
        guard let manager = app.walletManager,
              let selectedWallet = Database().globalConfig().selectedWallet(),
              selectedWallet == manager.id
        else {
            return setInvalidLabels()
        }

        try manager.importLabels(labels: labels)
        app.alertState = .init(.importedLabelsSuccessfully)
    }

    @MainActor
    private func handleMultiFormatError(_ error: Error) {
        switch error {
        case let multiFormatError as MultiFormatError:
            Log.error(
                "MultiFormat not recognized: \(multiFormatError): \(multiFormatError.description)"
            )
            app.alertState = TaggedItem(.invalidFormat)

        default:
            Log.error("Unable to handle scanned code, error: \(error)")
            app.alertState = TaggedItem(.invalidFileFormat)
        }
    }

    @MainActor
    func handleNfcScan(_ nfcMessage: NfcMessage) {
        guard admitRequest() != nil else { return }

        do {
            let multiFormat = try nfcMessage.tryIntoMultiFormat()
            handleMultiFormat(multiFormat)
        } catch {
            switch error {
            case let multiFormatError as MultiFormatError:
                Log.error(
                    "MultiFormat not recognized: \(multiFormatError): \(multiFormatError.description)"
                )
                app.alertState = TaggedItem(
                    .invalidFormat
                )

            default:
                Log.error("Unable to handle scanned code, error: \(error)")
                app.alertState = TaggedItem(
                    .invalidFileFormat
                )
            }
        }
    }

    @MainActor
    func handleOpenURL(_ url: URL) {
        guard let session = admitRequest() else { return }

        do {
            if let request = try AddressWithNetwork.paymentRequest(from: url) {
                handleAddress(request, in: session)
                return
            }
        } catch {
            app.alertState = TaggedItem(.invalidPaymentRequest)
            return
        }

        if handleKeyTeleportUrl(url) {
            return
        }

        guard url.isFileURL else { return }

        // a document opened in place from Files lives outside the container and is readable only
        // while security-scoped access is held; copies in the app's Inbox need none and return false
        let isAccessingScopedResource = url.startAccessingSecurityScopedResource()
        defer {
            if isAccessingScopedResource { url.stopAccessingSecurityScopedResource() }
        }

        // the file handler takes a file system path, and absoluteString would hand it a file:// URL
        let fileHandler = FileHandler(filePath: url.path)

        do {
            let readResult = try fileHandler.read()
            try handleFileMultiFormat(readResult, in: session)
        } catch {
            switch error {
            case let FileHandlerError.NotRecognizedFormat(multiFormatError):
                Log.error("Unrecognized format multi format error: \(multiFormatError)")
                app.alertState = TaggedItem(
                    .invalidFileFormat
                )

            case let FileHandlerError.OpenFile(error):
                Log.error("File handler error: \(error)")

            case let FileHandlerError.ReadFile(error):
                Log.error("Unable to read file: \(error)")

            case FileHandlerError.FileNotFound:
                Log.error("File not found")

            default:
                Log.error("Unknown error file handling file: \(error)")
            }
        }
    }

    @MainActor
    private func handleFileMultiFormat(_ multiFormat: MultiFormat, in session: UnlockedSession) throws {
        switch multiFormat {
        case let .mnemonic(mnemonic):
            importHotWallet(mnemonic.words())
        case let .hardwareExport(export):
            importColdWallet(export, in: session)
        case let .address(addressWithNetwork):
            handleAddress(addressWithNetwork, in: session)
        case let .transaction(transaction):
            handleTransaction(transaction)
        case let .tapSignerUnused(tapSigner):
            app.sheetState = .init(.tapSigner(TapSignerRoute.initSelect(tapSigner)))
        case let .tapSignerReady(tapSigner):
            let panic =
                "TAPSIGNER not implemented \(tapSigner) doesn't make sense for file import"
            Log.error(panic)
        case let .bip329Labels(labels):
            guard let manager = app.walletManager,
                  let selectedWallet = Database().globalConfig().selectedWallet(),
                  selectedWallet == manager.id
            else {
                return setInvalidLabels()
            }

            try manager.importLabels(labels: labels)
        case let .signedPsbt(psbt):
            handleSignedPsbt(psbt)
        case let .keyTeleportReceiver(packet):
            handleKeyTeleportReceiver(packet)
        case let .keyTeleportSender(packet):
            handleKeyTeleportSender(packet)
        }
    }

    @MainActor
    private func importHotWallet(_ words: [String]) {
        do {
            let manager = ImportWalletManager()
            let walletMetadata = try manager.rust.importWallet(enteredWords: [words])
            try app.selectWalletOrThrow(walletMetadata.id)
        } catch let error as ImportWalletError {
            switch error {
            case let .InvalidWordGroup(error):
                Log.debug("Invalid words: \(error)")
                app.alertState = TaggedItem(.invalidWordGroup)
            case let .WalletAlreadyExists(walletId):
                Log.warn("Attempted to import words for an existing hot wallet: \(walletId)")
                app.alertState = TaggedItem(.duplicateWallet(walletId: walletId))
            default:
                Log.error("Unable to import wallet: \(error)")
                app.alertState = TaggedItem(
                    .errorImportingHotWallet
                )
            }
        } catch {
            Log.error("Unknown error \(error)")
            app.alertState = TaggedItem(
                .errorImportingHotWallet
            )
        }
    }

    @MainActor
    private func importColdWallet(_ export: HardwareExport, in session: UnlockedSession) {
        do {
            let wallet = try Wallet.newFromExport(export: export)
            let id = wallet.id()
            Log.debug("Imported Wallet: \(id)")

            if app.walletManager?.id != id {
                try app.selectWalletOrThrow(id)
            }

            guard let manager = app.walletManager,
                  manager.id == id,
                  manager.walletMetadata.walletType != .hot
            else {
                app.alertState = TaggedItem(.importedSuccessfully)
                return
            }

            startedWork = Task { @MainActor in
                let alert: AppAlertState
                do {
                    try await manager.setWalletType(.cold)
                    alert = .importedSuccessfully
                } catch {
                    Log.error("Unable to finish the hardware wallet import: \(error)")
                    alert = .errorImportingHardwareWallet
                }

                // the import still finishes after a lock, but its message belongs to the session
                // that asked for it
                guard session.isCurrent else { return }

                app.alertState = TaggedItem(alert)
            }
        } catch let WalletError.WalletAlreadyExists(id) {
            app.alertState = TaggedItem(.duplicateWallet(walletId: id))

            if (try? app.selectWalletOrThrow(id)) == nil {
                app.alertState = TaggedItem(.unableToSelectWallet)
            }
        } catch {
            app.alertState = TaggedItem(
                .errorImportingHardwareWallet
            )
        }
    }

    @MainActor
    private func handleAddress(_ addressWithNetwork: AddressWithNetwork, in session: UnlockedSession) {
        let currentNetwork = Database().globalConfig().selectedNetwork()
        let address = addressWithNetwork.address()
        let network = addressWithNetwork.network()
        let selectedWallet = Database().globalConfig().selectedWallet()

        if selectedWallet == nil {
            app.alertState = TaggedItem(AppAlertState.noWalletSelected(address: address))
            return
        }

        if !addressWithNetwork.isValidForNetwork(network: currentNetwork) {
            app.alertState = TaggedItem(
                AppAlertState.addressWrongNetwork(
                    address: address, network: network, currentNetwork: currentNetwork
                )
            )
            return
        }

        let scan = UUID()
        latestAddressScan = scan
        let alertChangesBefore = app.alertChanges

        startedWork = Task { @MainActor in
            let alert = await foundAddressAlert(address: addressWithNetwork)

            // anything that happened while the lookup ran makes this alert stale: a newer address,
            // another alert shown or dismissed from any path, a wallet or mode switch, or a lock
            let selectedNow = Database().globalConfig().selectedWallet()
            guard session.isCurrent,
                  latestAddressScan == scan,
                  app.alertChanges == alertChangesBefore,
                  selectedNow == selectedWallet
            else { return }

            app.alertState = TaggedItem(alert)
        }
    }

    @MainActor
    private func handleTransaction(_ transaction: BitcoinTransaction) {
        Log.debug(
            "Received BitcoinTransaction: \(transaction): \(transaction.txIdHash())"
        )

        let db = Database().unsignedTransactions()
        let txnRecord = db.getTx(txId: transaction.unsignedTxId())

        guard let txnRecord else {
            Log.error("No unsigned transaction found for \(transaction.unsignedTxId())")
            app.alertState = .init(.noUnsignedTransactionFound(txId: transaction.unsignedTxId()))
            return
        }

        let route = RouteFactory().sendConfirmSignedTransaction(
            id: txnRecord.walletId(),
            details: txnRecord.confirmDetails(),
            transaction: transaction,
            feeBump: txnRecord.feeBump()
        )

        app.pushRoute(route)
    }

    @MainActor
    private func handleSignedPsbt(_ psbt: Psbt) {
        Log.debug("Received signed PSBT: \(psbt.txId())")

        let db = Database().unsignedTransactions()
        let txnRecord = db.getTx(txId: psbt.txId())

        guard let txnRecord else {
            Log.error("No unsigned transaction found for PSBT \(psbt.txId())")
            app.alertState = .init(.noUnsignedTransactionFound(txId: psbt.txId()))
            return
        }

        let route = RouteFactory().sendConfirmSignedPsbt(
            id: txnRecord.walletId(),
            details: txnRecord.confirmDetails(),
            psbt: psbt,
            feeBump: txnRecord.feeBump()
        )

        app.pushRoute(route)
    }

    @MainActor
    private func setInvalidLabels() {
        app.alertState = TaggedItem(
            .general(
                title: String(localized: "Invalid File Format"),
                message: String(localized: "Currently BIP329 labels must be imported through the wallet actions")
            )
        )
    }
}

extension AddressWithNetwork {
    /// Returns nil for other URL handlers and throws for an invalid payment
    static func paymentRequest(from url: URL) throws -> AddressWithNetwork? {
        guard let scheme = url.scheme, ["bitcoin", "cove"].contains(scheme.lowercased()) else { return nil }

        // keep the encoded query intact for the BIP21 parser
        return try AddressWithNetwork(address: "bitcoin:" + url.absoluteString.dropFirst(scheme.count + 1))
    }
}
