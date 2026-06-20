import SwiftUI

@Observable final class ScanManager {
    static let shared = ScanManager()

    var app: AppManager {
        AppManager.shared
    }

    /// The latest scanned address, so an older address's alert never replaces a newer one's
    @ObservationIgnored private var latestAddressScan = UUID()

    @MainActor
    func handleMultiFormat(_ multiFormat: MultiFormat) {
        do {
            try handleRecognizedMultiFormat(multiFormat)
        } catch {
            handleMultiFormatError(error)
        }
    }

    @MainActor
    private func handleRecognizedMultiFormat(_ multiFormat: MultiFormat) throws {
        switch multiFormat {
        case let .mnemonic(mnemonic):
            importHotWallet(mnemonic.words())
        case let .hardwareExport(export):
            importColdWallet(export)
        case let .address(addressWithNetwork):
            handleAddress(addressWithNetwork)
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
            app.alertState = TaggedItem(.invalidFormat(message: multiFormatError.description))

        default:
            Log.error("Unable to handle scanned code, error: \(error)")
            app.alertState = TaggedItem(.invalidFileFormat(message: error.localizedDescription))
        }
    }

    @MainActor
    func handleNfcScan(_ nfcMessage: NfcMessage) {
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
        do {
            if let request = try AddressWithNetwork.paymentRequest(from: url) {
                handleAddress(request)
                return
            }
        } catch {
            app.alertState = TaggedItem(.invalidFormat(message: "Invalid Bitcoin payment request."))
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
            try handleFileMultiFormat(readResult)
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
    private func handleFileMultiFormat(_ multiFormat: MultiFormat) throws {
        switch multiFormat {
        case let .mnemonic(mnemonic):
            importHotWallet(mnemonic.words())
        case let .hardwareExport(export):
            importColdWallet(export)
        case let .address(addressWithNetwork):
            handleAddress(addressWithNetwork)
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
    private func importLabels(_ labels: Bip329Labels) {
        guard let manager = app.walletManager,
              let selectedWallet = Database().globalConfig().selectedWallet(),
              selectedWallet == manager.id
        else {
            return setInvalidLabels()
        }

        do {
            try manager.importLabels(labels: labels)
            app.alertState = .init(.importedLabelsSuccessfully)
        } catch {
            Log.error("Failed to import labels: \(error)")
            app.alertState = TaggedItem(
                .general(
                    title: String(localized: "Invalid File Format"),
                    message: String(localized: "Failed to import labels")
                )
            )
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
    private func importColdWallet(_ export: HardwareExport) {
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

            Task { @MainActor in
                do {
                    try await manager.setWalletType(.cold)
                    app.alertState = TaggedItem(.importedSuccessfully)
                } catch {
                    app.alertState = TaggedItem(
                        .errorImportingHardwareWallet(message: error.localizedDescription)
                    )
                }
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
    private func handleAddress(_ addressWithNetwork: AddressWithNetwork) {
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

        Task { @MainActor in
            let alert = await foundAddressAlert(address: addressWithNetwork)

            // anything that happened while the lookup ran makes this alert stale: a newer address,
            // another alert shown or dismissed from any path, or a wallet or mode switch
            let selectedNow = Database().globalConfig().selectedWallet()
            guard latestAddressScan == scan,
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
            transaction: transaction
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
            psbt: psbt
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
