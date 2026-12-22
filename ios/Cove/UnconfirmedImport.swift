import SwiftUI

/// What a KeyTeleport link or an opened file holds
enum OpenedContents {
    case keyTeleportLink(MultiFormat)
    case file(MultiFormat)

    fileprivate var format: MultiFormat {
        switch self {
        case let .keyTeleportLink(format), let .file(format): format
        }
    }
}

/// An import or KeyTeleport packet opened behind the lock, which acts only if the user confirms it
///
/// Only a wallet, labels or a KeyTeleport packet can become one. It belongs to the session the unlock
/// opened, and `ScanManager.confirm` is the only thing that acts on it
struct UnconfirmedImport {
    enum Kind: Equatable {
        case wallet
        case labels
        case keyTeleport
    }

    let kind: Kind
    let contents: OpenedContents
    let session: UnlockedSession

    @MainActor
    init?(_ contents: OpenedContents, in session: ResumedSession) {
        switch contents.format {
        case .mnemonic, .hardwareExport:
            kind = .wallet
        case .bip329Labels:
            kind = .labels
        case .keyTeleportReceiver, .keyTeleportSender:
            kind = .keyTeleport
        case .address, .transaction, .signedPsbt, .tapSignerUnused, .tapSignerReady:
            return nil
        }

        self.contents = contents
        self.session = session.unlocked
    }

    /// Whether the session it was opened in goes on, without which confirming it does nothing
    @MainActor
    var isCurrent: Bool { session.isCurrent }
}

extension UnconfirmedImport: TaggedAlertPresentable {
    func alert(context scanner: ScanManager) -> AnyAlertBuilder {
        AlertBuilder(title: title, message: message) {
            Button(confirmTitle) { scanner.confirm(self) }
            Button("Cancel", role: .cancel) {}
        }.eraseToAny()
    }

    private var title: LocalizedStringKey {
        switch kind {
        case .wallet: "Import Wallet?"
        case .labels: "Import Labels?"
        case .keyTeleport: "Continue KeyTeleport?"
        }
    }

    private var message: LocalizedStringKey {
        switch kind {
        case .wallet: "You opened a wallet while Cove was locked. Do you want to import it?"
        case .labels: "You opened labels while Cove was locked. Do you want to import them into the current wallet?"
        case .keyTeleport: "You opened a KeyTeleport request while Cove was locked. Do you want to continue?"
        }
    }

    private var confirmTitle: LocalizedStringKey {
        kind == .keyTeleport ? "Continue" : "Import"
    }
}
