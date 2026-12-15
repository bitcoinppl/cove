import SwiftUI

struct MainSettingsCloudBackupSection: View {
    let isVisible: Bool
    let onEnable: () -> Void
    let onOpenDetail: () -> Void

    @State private var manager = CloudBackupManager.shared

    var body: some View {
        if isVisible {
            Section(header: Text("Cloud Backup")) {
                MainSettingsCloudBackupBodyContent(
                    body: manager.screen.body,
                    status: manager.screen.settingsRow,
                    onEnable: onEnable,
                    onOpenDetail: onOpenDetail
                )
            }
        }
    }
}

private struct MainSettingsCloudBackupBodyContent: View {
    private let content: AnyView

    init(
        body: CloudBackupScreenBody,
        status: CloudBackupSettingsRowStatus,
        onEnable: @escaping () -> Void,
        onOpenDetail: @escaping () -> Void
    ) {
        content = switch body {
        case .disabled:
            AnyView(SettingsRow(
                title: String(localized: "Enable Cloud Backup"),
                symbol: "icloud.and.arrow.up",
                onTapGesture: onEnable
            ))
        case .enabling:
            AnyView(MainSettingsCloudBackupEnablingRow())
        case .restoring:
            AnyView(MainSettingsCloudBackupRestoringRow())
        case .pendingEnableRecovery:
            AnyView(MainSettingsCloudBackupRecoveryContent(onReview: onEnable))
        case .loadFailed:
            AnyView(MainSettingsCloudBackupErrorContent(
                message: "Cove couldn't load Cloud Backup on this device",
                onReview: onOpenDetail
            ))
        case .corrupted:
            AnyView(MainSettingsCloudBackupErrorContent(
                message: "Cove can't read the Cloud Backup settings on this device",
                onReview: onOpenDetail
            ))
        case .configured, .finishingDisable, .driveAccountSwitch:
            AnyView(MainSettingsCloudBackupEnabledRow(
                status: status,
                onOpenDetail: onOpenDetail
            ))
        // a paused Enable goes on from the Enable sheet, which finishes it; other paused work
        // belongs to the configured backup, whose detail screen draws the confirmation
        case let .savedPasskeyConfirmation(paused):
            AnyView(MainSettingsCloudBackupEnabledRow(
                status: status,
                onOpenDetail: paused.lifecycle == .enable ? onEnable : onOpenDetail
            ))
        }
    }

    var body: some View {
        content
    }
}

private struct MainSettingsCloudBackupRecoveryContent: View {
    let onReview: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Image(systemName: "exclamationmark.icloud")
                    .foregroundStyle(Color.statusWarning)
                Text("Cloud Backup Needs Recovery")
            }
            Text("Open to review interrupted setup")
                .font(.caption)
                .foregroundStyle(.secondary)
        }

        SettingsRow(title: String(localized: "Review"), symbol: "arrow.right", onTapGesture: onReview)
    }
}

private struct MainSettingsCloudBackupErrorContent: View {
    let message: String
    let onReview: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Image(systemName: "exclamationmark.icloud")
                    .foregroundStyle(Color.statusError)
                Text("Cloud Backup Error")
            }
            Text(message)
                .font(.caption)
                .foregroundStyle(.secondary)
        }

        SettingsRow(title: String(localized: "Review"), symbol: "arrow.right", onTapGesture: onReview)
    }
}

struct MainSettingsCloudBackupEnablingRow: View {
    var body: some View {
        HStack {
            SettingsIcon(symbol: "icloud.and.arrow.up")
            Text("Setting up cloud backup...")
                .font(.subheadline)
                .padding(8)
            Spacer()
            ProgressView()
        }
    }
}

struct MainSettingsCloudBackupEnabledRow: View {
    let status: CloudBackupSettingsRowStatus
    let onOpenDetail: () -> Void

    var body: some View {
        Button(action: onOpenDetail) {
            HStack {
                MainSettingsCloudBackupEnabledStatus(status: status)
                Spacer()
                settingsChevron
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .frame(minHeight: 44)
        .accessibilityHint("Opens Cloud Backup details")
        // the title follows Rust's status, so a test that can't know it opens the row by this
        .accessibilityIdentifier("settings.cloudBackup")
    }

    private var settingsChevron: some View {
        Image(systemName: "chevron.right")
            .foregroundColor(Color(UIColor.tertiaryLabel))
            .font(.footnote)
            .fontWeight(.semibold)
    }
}

struct MainSettingsCloudBackupEnabledStatus: View {
    private let presentation: MainSettingsCloudBackupStatusPresentation

    init(status: CloudBackupSettingsRowStatus) {
        presentation = MainSettingsCloudBackupStatusPresentation(status: status)
    }

    var body: some View {
        Image(systemName: presentation.symbol)
            .foregroundStyle(presentation.color)

        VStack(alignment: .leading, spacing: 2) {
            Text(presentation.title)
                .uiTestTruncationProbe()

            if let message = presentation.message {
                Text(message)
                    .font(.caption2)
                    .uiTestTruncationProbe()
                    .foregroundStyle(presentation.color)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}

private struct MainSettingsCloudBackupStatusPresentation {
    let symbol: String
    let title: String
    let message: String?
    let color: Color

    private init(symbol: String, title: String, message: String?, color: Color) {
        self.symbol = symbol
        self.title = title
        self.message = message
        self.color = color
    }

    // one exhaustive arm per status, so a status Rust adds fails to compile here; splitting it to
    // lower the count would need a default arm, which would hide that
    // swiftlint:disable:next cyclomatic_complexity
    init(status: CloudBackupSettingsRowStatus) {
        self = switch status {
        case .disabled, .disabling, .settingUp, .restoring:
            .inactive
        case .passkeyMissing:
            .passkeyMissing
        case .passkeyProviderUnsupported:
            .passkeyProviderUnsupported
        case .unverified:
            .unverified
        case .confirming:
            .confirming
        case .active:
            .active
        case .verificationRecommended:
            .verificationRecommended
        case .checkingSync:
            .checkingSync
        case .syncing:
            .syncing
        case .noFiles:
            .noFiles
        case .driveUnavailable:
            .driveUnavailable
        case .recoveryRequired:
            .recoveryRequired
        case .turnOffIncomplete:
            .turnOffIncomplete
        case .turnedOnAgain:
            .turnedOnAgain
        case .authorizationRequired, .accountUnavailable:
            .init(
                symbol: "exclamationmark.icloud",
                title: "iCloud Access Needed",
                message: "Open to reconnect iCloud Drive access",
                color: Color.statusWarning
            )
        case .error:
            .init(
                symbol: "exclamationmark.icloud",
                title: "Cloud Backup Error",
                message: "Open to review Cloud Backup",
                color: Color.statusError
            )
        }
    }

    private static let inactive = Self(
        symbol: "icloud",
        title: "Cloud Backup",
        message: nil,
        color: Color.secondary
    )
    private static let passkeyMissing = Self(
        symbol: "exclamationmark.icloud.fill",
        title: "Cloud Backup Passkey Missing",
        message: "Backups can't be restored until you add a new passkey",
        color: Color.statusWarning
    )
    private static let passkeyProviderUnsupported = Self(
        symbol: "exclamationmark.icloud.fill",
        title: "Cloud Backup Passkey Unsupported",
        message: "Open to choose a supported passkey provider",
        color: Color.statusWarning
    )
    private static let unverified = Self(
        symbol: "exclamationmark.icloud",
        title: "Cloud Backup Unverified",
        message: nil,
        color: Color.statusWarning
    )
    private static let confirming = Self(
        symbol: "arrow.clockwise.icloud",
        title: "Cloud Backup Confirming",
        message: nil,
        color: Color.statusInfo
    )
    private static let active = Self(
        symbol: "checkmark.icloud",
        title: "Cloud Backup Enabled",
        message: nil,
        color: Color.statusSuccess
    )
    private static let verificationRecommended = Self(
        symbol: "exclamationmark.icloud",
        title: "Cloud Backup Enabled",
        message: "Verification recommended",
        color: Color.statusWarning
    )
    private static let checkingSync = Self(
        symbol: "icloud",
        title: "Checking Cloud Backup",
        message: "Checking iCloud sync status",
        color: Color.secondary
    )
    private static let syncing = Self(
        symbol: "arrow.clockwise.icloud",
        title: "Cloud Backup Syncing",
        message: "Uploading latest changes",
        color: Color.statusInfo
    )
    private static let noFiles = Self(
        symbol: "icloud.slash",
        title: "Cloud Backup Needs Attention",
        message: "No iCloud backup files found",
        color: Color.statusWarning
    )
    private static let driveUnavailable = Self(
        symbol: "exclamationmark.icloud",
        title: "iCloud Drive Unavailable",
        message: "Open to review Cloud Backup",
        color: Color.statusWarning
    )
    private static let recoveryRequired = Self(
        symbol: "exclamationmark.icloud",
        title: "Cloud Backup Needs Recovery",
        message: "Open to review interrupted setup",
        color: Color.statusWarning
    )
    private static let turnOffIncomplete = Self(
        symbol: "exclamationmark.icloud",
        title: "Cloud Backup Is Being Turned Off",
        message: "Open to finish turning off Cloud Backup",
        color: Color.statusWarning
    )
    private static let turnedOnAgain = Self(
        symbol: "checkmark.icloud",
        title: "Cloud Backup Turned On Again",
        message: "Cove is backing up your wallets again",
        color: Color.statusInfo
    )
}

struct MainSettingsCloudBackupRestoringRow: View {
    var body: some View {
        HStack {
            ProgressView()
                .padding(.trailing, 8)
            Text("Restoring from cloud backup...")
        }
    }
}
