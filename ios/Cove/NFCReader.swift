//
//  NFCReader.swift
//  Cove
//
//  Created by Praveen Perera on 9/26/24.
//

import CoreNFC
import Foundation

@Observable
class NFCReader: NSObject, NFCTagReaderSessionDelegate {
    let consts: NfcConst
    let blocksToRead: Int

    var reader: FfiNfcReader
    var session: NFCTagReaderSession?

    /// What the last tag held, with where the app lock stood when it was read
    private(set) var scannedTag: ExternalRequest<NfcMessage>?

    var scannedMessage: NfcMessage? { scannedTag?.payload }

    var retries = 0
    var readBytes: Data
    var messageInfo: MessageInfo?

    /// The hardware identifier of the tag `readBytes` came from
    private var partialReadTag: Data?

    var readingMessage = ""
    var currentBlock = 0

    /// Reported to `NfcScanRegistry`, which the privacy cover and app lock consult
    var isScanning = false {
        didSet { NfcScanRegistry.set(ObjectIdentifier(self), isScanning: isScanning) }
    }

    /// The UI test NFC seam's pending read, which stands in for an NFC session in debug builds
    @ObservationIgnored private var scriptedScan: Task<Void, Never>?

    override init() {
        Log.debug("create nfc reader")
        consts = NfcConst()
        blocksToRead = Int(consts.numberOfBlocksPerChunk())
        reader = FfiNfcReader()
        readBytes = Data()
    }

    deinit {
        NfcScanRegistry.set(ObjectIdentifier(self), isScanning: false)
    }

    func scan() {
        Log.info("started scanning")

        guard !isScanning else { return }

        isScanning = true
        scannedTag = nil
        retries = 0

        #if DEBUG
            if let bridge = UITestTapSignerBridge.configured {
                scanBridge(bridge)
                return
            }

            if let path = UITestNfcNdefScript.path {
                scanScriptedMessage(at: path)
                return
            }
        #endif

        // CoreNFC calls the delegate and every tag command's completion on this queue, and they
        // change state SwiftUI observes, which only the main thread may do
        session = NFCTagReaderSession(
            pollingOption: [.iso14443, .iso15693],
            delegate: self,
            queue: .main
        )

        session?.alertMessage = String(localized: "Hold your iPhone near the NFC tag.")
        session?.begin()
    }

    #if DEBUG
        /// Reads the UI test card emulator's NDEF URL instead of a tag in an NFC session
        private func scanBridge(_ bridge: UITestTapSignerBridge) {
            Task { @MainActor in
                do {
                    let url = try await bridge.readNdefUrl()
                    isScanning = false
                    try receive(NfcMessage.tryNew(string: url, data: nil))
                } catch {
                    Log.error("UI test NFC read failed: \(error)")
                    isScanning = false
                }
            }
        }

        /// Reads the next NDEF message a UI test scripts as if a tag holding it were held to the
        /// phone; only the NFC session is replaced, the bytes go through CoreNFC's NDEF parser and
        /// the record processing a real tag read uses
        private func scanScriptedMessage(at path: String) {
            scriptedScan?.cancel()
            scriptedScan = Task { @MainActor in
                guard let data = await UITestNfcNdefScript.nextMessage(at: path) else { return }

                guard let message = NFCNDEFMessage(data: data) else {
                    Log.error("UI test NDEF message is not valid")
                    isScanning = false
                    return
                }

                isScanning = false
                receive(nfcMessage(from: message))
            }
        }
    #endif

    func resetReader() {
        Log.debug("reset reader")
        isScanning = false
        scriptedScan?.cancel()
        scriptedScan = nil
        discardPartialRead()
        partialReadTag = nil
    }

    /// Forgets a block read part way, leaving the scan itself going
    private func discardPartialRead() {
        reader = FfiNfcReader()
        readBytes = Data()
        messageInfo = nil
        currentBlock = 0
    }

    func tagReaderSession(_ session: NFCTagReaderSession, didDetect tags: [NFCTag]) {
        guard let tag = tags.first else {
            session.invalidate(errorMessage: String(localized: "No tag detected."))
            return
        }

        session.connect(to: tag) { error in
            if error != nil {
                session.invalidate(
                    errorMessage: String(localized: "Unable to connect to NFC tag. Please try again.")
                )
                return
            }

            switch tag {
            case let .iso15693(iso15693Tag):
                Log.debug("found tag iso15693: \(iso15693Tag)")
                self.readBlocks(tag: iso15693Tag, session: session)
            case let .iso7816(iso7816Tag):
                Log.debug("found tag iso7816")
                self.readNDEF(from: iso7816Tag, session: session)
            case let .miFare(miFareTag):
                Log.debug("found tag miFare")
                self.readNDEF(from: miFareTag, session: session)
            case let .feliCa(feliCaTag):
                Log.debug("found tag feliCa")
                self.readNDEF(from: feliCaTag, session: session)
            @unknown default:
                self.isScanning = false
                Log.error("unsupported tag type: \(tag)")
                session.invalidate(errorMessage: String(localized: "Unsupported tag type."))
            }
        }
    }

    func readBlocks(tag: NFCISO15693Tag, session: NFCTagReaderSession) {
        readingMessage = String(localized: "Reading tag. Please hold still.")
        session.alertMessage = readingMessage

        // saved bytes only resume on the tag they came from, since another tag can start with the
        // same bytes, such as the unsigned and the signed export of one transaction
        if partialReadTag != tag.identifier {
            discardPartialRead()
            partialReadTag = tag.identifier
        }

        // when readBlocks is called if the old one is in started status then this might be the user trying to scan the same tag again
        guard reader.isStarted(), !readBytes.isEmpty else {
            readNextBlock(tag: tag, session: session)
            return
        }

        prepareToResumeReading(tag: tag, session: session)
    }

    /// Checks whether the tag is the one a read left part way, and reads on from where that read
    /// stopped if it is, or from the start if it isn't
    ///
    /// The next block read waits for this check, since a different tag read from the old offset
    /// would start without its message header
    private func prepareToResumeReading(tag: NFCISO15693Tag, session: NFCTagReaderSession) {
        // read the first block chunk
        tag.readMultipleBlocks(
            requestFlags: .highDataRate,
            blockRange: NSRange(location: 0, length: blocksToRead)
        ) { data, error in
            if let error {
                self.retries += 1
                guard self.retries < 10 else {
                    Log.error("resume check failed, retries exhausted: \(error.localizedDescription)")
                    self.tagReaderSession(session, didInvalidateWithError: error)
                    return
                }

                Log.error("Error reading block: \(error.localizedDescription)")
                self.readBlocks(tag: tag, session: session)
                return
            }

            // successful read, reset retries
            self.retries = 0

            // if resumable, keep the current block at the amount of data already read
            let data = data.flatMap(\.self)
            if (try? self.reader.isResumeable(data: Data(data))) != nil {
                Log.info("Resuming from block: \(self.currentBlock)")
            } else {
                // reset reader and bytes read
                Log.warn("Trying to scan a different NFC message, resetting")
                self.discardPartialRead()
            }

            self.readNextBlock(tag: tag, session: session)
        }
    }

    private func readNextBlock(tag: NFCISO15693Tag, session: NFCTagReaderSession) {
        Log.debug("current block: \(currentBlock)")

        // already complete
        guard scannedMessage == nil else {
            Log.warn("scanning complete")
            isScanning = false
            self.session?.invalidate()
            self.session = nil
            return
        }

        let blockRange = NSRange(location: currentBlock, length: blocksToRead)
        tag.extendedReadMultipleBlocks(requestFlags: .highDataRate, blockRange: blockRange) {
            data, error in
            if let error {
                self.handleBlockReadFailure(error, tag: tag, session: session)
                return
            }

            self.handleSuccessfulBlockRead(data, tag: tag, session: session)
        }
    }

    private func handleSuccessfulBlockRead(
        _ data: [Data],
        tag: NFCISO15693Tag,
        session: NFCTagReaderSession
    ) {
        readingMessage.append(".")
        session.alertMessage = readingMessage

        let dataChunk = data.flatMap(\.self)
        currentBlock += blocksToRead
        retries = 0
        readBytes.append(contentsOf: dataChunk)

        // has read enough data to get the message; a complete read has already closed the
        // session, whether or not it found a message, so nothing more is read from it
        if let messageInfo, readBytes.count >= messageInfo.fullMessageLength {
            switch parseAndHandleResult(session: session) {
            case .complete: return
            case let .error(error):
                tagReaderSession(session, didInvalidateWithError: error)
                return
            case .incomplete: break
            }
        } else if messageInfo == nil {
            switch parseAndHandleResult(session: session) {
            case .complete: return
            case .error:
                // the session is still open, so CoreNFC's own NDEF reader can try the tag
                Log.warn(
                    "Trying to read TAG in unsupported format, falling back to built in NDEF reader"
                )
                readNDEF(from: tag, session: session)
                return
            case .incomplete: break
            }
        }

        readNextBlock(tag: tag, session: session)
    }

    private func handleBlockReadFailure(
        _ error: any Error,
        tag: NFCISO15693Tag,
        session: NFCTagReaderSession
    ) {
        if retries < 10 {
            Log.warn("read error: \(error.localizedDescription), retrying")
            retries += 1
            readNextBlock(tag: tag, session: session)
            return
        }

        Log.error("read error, retries exhausted: \(error.localizedDescription)")
        tagReaderSession(session, didInvalidateWithError: error)
    }

    private func parseAndHandleResult(session: NFCTagReaderSession) -> ParsingState {
        switch Result(catching: { try self.reader.parse(data: self.readBytes) }) {
        case let .success(.incomplete(result)):
            Log.debug("succesfully scanned incomplete record")

            // the read goes on to the next blocks under the same NFC sheet, so the scan stays open
            messageInfo = result.messageInfo
            readBytes = result.leftOverBytes
            return .incomplete

        case let .success(.complete(_, records)):
            Log.debug("succesfully scanned \(records.count) records")
            isScanning = false
            resetReader()

            let scannedMessageString = records.first.flatMap { reader.stringFromRecord(record: $0) }
            var scannedMessageData: Data? = nil

            if scannedMessageString == nil {
                Log.debug("scannedMessage string is empty")
                if case let .data(data) = records.first?.payload {
                    Log.debug("found scanned message data \(data)")
                    scannedMessageData = data
                }
            }

            if records.count > 1 {
                Log.debug("more than one record found, take all non text data")
                scannedMessageData = reader.dataFromRecords(records: records)
            }

            finishRead(nfcMessage(string: scannedMessageString, data: scannedMessageData), session: session)
            return .complete

        // the caller decides whether to close the session or fall back to CoreNFC's NDEF reader
        case let .failure(error):
            Log.debug("parse and handle result error: \(error)")
            discardPartialRead()
            return .error(error)
        }
    }

    /// fallback function
    func readNDEF(from tag: some NFCNDEFTag, session: NFCTagReaderSession) {
        Log.debug("reading NDEF message from tag: \(tag)")
        session.alertMessage = String(localized: "Reading data. Please hold still.")

        tag.readNDEF { message, error in
            if let error, message == nil {
                Log.error("read error: \(error.localizedDescription)")
                self.isScanning = false
                session.invalidate(errorMessage: String(localized: "Unable to read NFC tag. Please try again."))
                return
            }

            guard let message else {
                Log.error("no NDEF message found")
                self.isScanning = false
                session.invalidate(errorMessage: String(localized: "Unable to read NFC tag. Please try again."))
                return
            }

            self.finishRead(self.nfcMessage(from: message), session: session)
        }
    }

    /// Ends the scan with what the tag held, and closes the system sheet saying whether it worked
    ///
    /// A session left open after the read shows "Reading data" until CoreNFC times it out, so a
    /// tag with nothing Cove can read closes it with an error instead
    private func finishRead(_ message: NfcMessage?, session: NFCTagReaderSession) {
        isScanning = false
        receive(message)

        guard message != nil else {
            session.invalidate(errorMessage: "This tag doesn't hold anything Cove can read.")
            return
        }

        session.alertMessage = "Tag read successfully!"
        session.invalidate()
    }

    /// Stores what a tag held, recording where the app lock stands now
    func receive(_ message: NfcMessage?) {
        scannedTag = message.map { ExternalRequest($0) }
    }

    /// The text and binary data an NDEF message's records hold, or nil when it holds neither
    func nfcMessage(from message: NFCNDEFMessage) -> NfcMessage? {
        Log.debug("processing NDEF message, \(message.length) bytes")
        var textMessage: String? = nil
        var binaryData: Data? = nil

        Log.debug("num of records: \(message.records.count)")
        for record in message.records {
            Log.debug("record type: \(record.typeNameFormat)")
            let typeString = String(data: record.type, encoding: .utf8)
            if let type = typeString {
                Log.debug("type: \(type)")
            }

            // handle external type records (includes bitcoin.org:txn for signed transactions)
            if record.typeNameFormat == .nfcExternal {
                Log.debug("External type record with \(record.payload.count) bytes")
                binaryData = record.payload
                continue
            }

            // handle well-known record types
            if record.typeNameFormat == .nfcWellKnown {
                // URI record (type "U") - used by ColdCard PushTx
                if typeString == "U", let uri = record.wellKnownTypeURIPayload()?.absoluteString {
                    // only the length, since a PushTx URI carries the signed transaction
                    Log.debug("Found URI, \(uri.count) characters")
                    textMessage = uri
                    continue
                }

                // text record (type "T"): the payload starts with a status byte and a language
                // code, which aren't part of the text, so a key or address on a tag written by a
                // generic NFC app would fail to parse with them
                if typeString == "T", let text = record.wellKnownTypeTextPayload().0 {
                    // only the length, since a tag's text can be a key or a recovery phrase
                    Log.debug("Found text record, \(text.count) characters")
                    textMessage = text
                    continue
                }

                // other well-known types
                if let payload = String(data: record.payload, encoding: .utf8) {
                    textMessage = payload
                }
            } else if let payload = String(data: record.payload, encoding: .utf8) {
                textMessage = payload
            }

            Log.debug("id: \(record.identifier)")
        }

        Log.debug("NDEF message text: \(textMessage?.count ?? 0) characters, binary: \(binaryData?.count ?? 0) bytes")
        return nfcMessage(string: textMessage, data: binaryData)
    }

    private func nfcMessage(string: String?, data: Data?) -> NfcMessage? {
        do {
            return try NfcMessage.tryNew(string: string, data: data)
        } catch {
            Log.warn("NFC tag held nothing Cove can read: \(error)")
            return nil
        }
    }

    func tagReaderSessionDidBecomeActive(_: NFCTagReaderSession) {
        Log.debug("Tag reader session did become active.")
    }

    func tagReaderSession(_ session: NFCTagReaderSession, didInvalidateWithError error: any Error) {
        Log.error("Tag reader session did invalidate with error: \(error.localizedDescription)")
        isScanning = false

        switch error as? NFCReaderError {
        case .none:
            session.invalidate(errorMessage: String(localized: "Unable to read NFC tag. Please try again."))
        case let .some(error):
            switch error.code {
            case .readerTransceiveErrorTagConnectionLost:
                session.invalidate(
                    errorMessage: String(localized: "Tag connection lost. Please hold your phone still.")
                )
            default:
                session.invalidate(errorMessage: String(localized: "Unable to read NFC tag. Please try again."))
            }
        }
    }
}

/// should continue reading next block
private enum ParsingState {
    case incomplete
    case complete
    case error(any Error)
}
