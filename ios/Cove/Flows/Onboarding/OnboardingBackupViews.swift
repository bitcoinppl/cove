import CoreImage.CIFilterBuiltins
import MijickPopups
import SwiftUI
import UIKit

struct OnboardingCreatingWalletView: View {
    let onContinue: () -> Void
    @State private var didAdvance = false

    var body: some View {
        VStack(spacing: 0) {
            Spacer(minLength: 0)

            OnboardingStatusHero(
                systemImage: "wallet.bifold",
                pulse: true,
                iconSize: 22
            )

            Spacer()
                .frame(height: 40)

            VStack(spacing: 12) {
                Text("Creating your wallet")
                    .font(OnboardingRecoveryTypography.compactTitle)
                    .foregroundStyle(.white)

                Text("Generating keys and preparing your backup flow")
                    .font(OnboardingRecoveryTypography.body)
                    .foregroundStyle(.coveLightGray.opacity(0.72))
                    .multilineTextAlignment(.center)

                ProgressView()
                    .tint(.white)
                    .padding(.top, 8)
            }
            .padding(.horizontal, 24)

            Spacer(minLength: 0)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .onboardingRecoveryBackground()
        .task {
            guard !didAdvance else { return }

            do {
                try await Task.sleep(for: .milliseconds(900))
            } catch is CancellationError {
                return
            } catch {
                return
            }

            guard !didAdvance else { return }
            didAdvance = true
            onContinue()
        }
    }
}

struct OnboardingBackupWalletView: View {
    let branch: OnboardingBranch?
    let secretWordsSaved: Bool
    let cloudBackupEnabled: Bool
    let wordCount: Int
    let onShowWords: () -> Void
    let onEnableCloudBackup: () -> Void
    let onContinue: () -> Void

    private var canContinue: Bool {
        secretWordsSaved || cloudBackupEnabled
    }

    private var title: LocalizedStringKey {
        if branch == .exchange {
            return "Back up your wallet before funding it"
        }

        return "Back up your wallet"
    }

    private var subtitle: LocalizedStringKey {
        if branch == .exchange {
            return
                "You’ll fund this wallet next. Save your recovery words or enable Cloud Backup first."
        }

        return "Choose at least one backup method before continuing."
    }

    var body: some View {
        OnboardingPromptScreen(
            icon: "lock.doc",
            title: title,
            subtitle: subtitle
        ) {
            VStack(spacing: 14) {
                OnboardingStatusCard(
                    title: "Save recovery words",
                    subtitle: "Write down your \(wordCount)-word recovery phrase offline",
                    systemImage: "doc.text",
                    isComplete: secretWordsSaved,
                    actionTitle: secretWordsSaved ? "Saved" : "Show Words",
                    action: onShowWords
                )

                OnboardingStatusCard(
                    title: "Enable Cloud Backup",
                    subtitle: "Encrypt and store a backup in iCloud protected by your passkey",
                    systemImage: "icloud.and.arrow.up",
                    isComplete: cloudBackupEnabled,
                    actionTitle: cloudBackupEnabled ? "Enabled" : "Enable",
                    action: onEnableCloudBackup
                )
            }

            Button("Continue", action: onContinue)
                .buttonStyle(OnboardingPrimaryButtonStyle())
                .disabled(!canContinue)
        }
    }
}

struct OnboardingSecretWordsView: View {
    let words: [String]
    let onBack: () -> Void
    let onSaved: () -> Void

    private let columns = Array(repeating: GridItem(.flexible(), spacing: 12), count: 2)

    var body: some View {
        GeometryReader { proxy in
            ZStack(alignment: .bottom) {
                ScrollView {
                    VStack(spacing: 24) {
                        HStack {
                            Button("Back", action: onBack)
                                .foregroundStyle(.white)
                                .font(.headline)
                            Spacer()
                        }
                        .padding(.top, 20)

                        VStack(spacing: 12) {
                            Text("Your Recovery Words")
                                .font(.system(size: 34, weight: .semibold))
                                .foregroundStyle(.white)
                                .frame(maxWidth: .infinity, alignment: .leading)

                            Text(
                                "Write these down exactly in order and keep them offline. Anyone with these words can control your Bitcoin."
                            )
                            .font(.footnote)
                            .foregroundStyle(.coveLightGray.opacity(0.74))
                            .frame(maxWidth: .infinity, alignment: .leading)
                        }

                        let wordCards = onboardingWordsInTwoColumnVisualOrder(words)

                        LazyVGrid(columns: columns, spacing: 12) {
                            ForEach(wordCards) { wordCard in
                                OnboardingWordCard(index: wordCard.index, word: wordCard.word)
                            }
                        }
                    }
                    .padding(.horizontal, 24)
                    .padding(.bottom, 140)
                }

                Button("I Saved These Words", action: onSaved)
                    .buttonStyle(OnboardingPrimaryButtonStyle())
                    .padding(.horizontal, 24)
                    .padding(.bottom, 56)
            }
            .frame(width: proxy.size.width, height: proxy.size.height)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .onboardingRecoveryBackground()
    }
}

struct OnboardingWordCardItem: Equatable, Identifiable {
    let index: Int
    let word: String

    var id: Int {
        index
    }
}

func onboardingWordsInTwoColumnVisualOrder(_ words: [String]) -> [OnboardingWordCardItem] {
    let rows = onboardingWordGridRowCount(words.count)

    return (0 ..< rows).flatMap { row in
        let leftIndex = row
        let rightIndex = row + rows

        return [
            onboardingWordCardItem(words: words, index: leftIndex),
            onboardingWordCardItem(words: words, index: rightIndex),
        ].compactMap(\.self)
    }
}

private func onboardingWordCardItem(words: [String], index: Int) -> OnboardingWordCardItem? {
    guard words.indices.contains(index) else { return nil }

    return OnboardingWordCardItem(index: index + 1, word: words[index])
}

private func onboardingWordGridRowCount(_ wordCount: Int) -> Int {
    max((wordCount + 1) / 2, 1)
}

enum OnboardingCloudBackupStepPresentation: Equatable {
    case enable
    case pendingEnableRecovery(CloudBackupPendingEnableRecovery)
}

enum OnboardingCloudBackupRecoveryIntent {
    case removeIncompleteSetup
    case skip
}

func onboardingCloudBackupStepPresentation(
    body: CloudBackupScreenBody
) -> OnboardingCloudBackupStepPresentation {
    guard case let .pendingEnableRecovery(recovery) = body else { return .enable }

    return .pendingEnableRecovery(recovery)
}

func routeOnboardingCloudBackupRecoveryIntent(
    _ intent: OnboardingCloudBackupRecoveryIntent,
    dispatch: (CloudBackupManagerAction) -> Void,
    onSkip: () -> Void
) {
    switch intent {
    case .removeIncompleteSetup:
        dispatch(.confirmPendingEnableCleanup)
    case .skip:
        onSkip()
    }
}

struct OnboardingCloudBackupStepView: View {
    @State private var backupManager = CloudBackupManager.shared
    @State private var didReportEnabled = false

    let branch: OnboardingBranch?
    let onEnable: () -> Void
    let onEnabled: () -> Void
    let onSkip: () -> Void

    var body: some View {
        Group {
            switch onboardingCloudBackupStepPresentation(body: backupManager.screen.body) {
            case let .pendingEnableRecovery(recovery):
                CloudBackupPendingEnableRecoveryView(
                    recovery: recovery,
                    actions: backupManager.screen.actions,
                    onRemoveIncompleteSetup: {
                        routeRecoveryIntent(.removeIncompleteSetup)
                    },
                    onCancel: {
                        routeRecoveryIntent(.skip)
                    }
                )

            case .enable:
                OnboardingCloudBackupEnableContent(
                    branch: branch,
                    onEnable: onEnable,
                    onSkip: onSkip
                )
            }
        }
        .task(id: backupManager.enableCompletion?.id) {
            await completeIfReady()
        }
        .task(id: backupManager.screen.body) {
            await completeIfReady()
        }
    }

    private func routeRecoveryIntent(_ intent: OnboardingCloudBackupRecoveryIntent) {
        routeOnboardingCloudBackupRecoveryIntent(
            intent,
            dispatch: { backupManager.dispatch(action: $0) },
            onSkip: onSkip
        )
    }

    private func completeIfReady() async {
        guard !didReportEnabled else { return }

        if let completion = backupManager.enableCompletion,
           isOnboardingCloudBackupEnableCompletion(completion.item)
        {
            backupManager.consumeEnableCompletion(completion)
            didReportEnabled = true
            onEnabled()
            return
        }

        let readiness = await backupManager.onboardingEnableCompletionReadiness()
        guard !didReportEnabled,
              shouldCompleteOnboardingCloudBackupFromPersistedState(readiness)
        else {
            return
        }

        didReportEnabled = true
        onEnabled()
    }
}

private struct OnboardingCloudBackupEnableContent: View {
    let branch: OnboardingBranch?
    let onEnable: () -> Void
    let onSkip: () -> Void

    var body: some View {
        switch branch {
        case .softwareImport:
            OnboardingSoftwareImportCloudBackupStepView(
                onEnable: onEnable,
                onSkip: onSkip
            )

        case .hardware:
            OnboardingHardwareImportCloudBackupStepView(
                onEnable: onEnable,
                onSkip: onSkip
            )

        case .newUser, .exchange, .softwareCreate, nil:
            OnboardingCloudBackupDetailsStepView(
                onEnable: onEnable,
                onSkip: onSkip,
                context: .standard
            )
        }
    }
}

private struct OnboardingSoftwareImportCloudBackupStepView: View {
    @State private var showingDetails = false

    let onEnable: () -> Void
    let onSkip: () -> Void

    var body: some View {
        if showingDetails {
            OnboardingCloudBackupDetailsStepView(
                onEnable: onEnable,
                onSkip: { showingDetails = false },
                context: .standard
            )
        } else {
            OnboardingSoftwareImportCloudBackupChoiceView(
                onEnable: { showingDetails = true },
                onSkip: onSkip
            )
        }
    }
}

private struct OnboardingHardwareImportCloudBackupStepView: View {
    @State private var showingDetails = false

    let onEnable: () -> Void
    let onSkip: () -> Void

    var body: some View {
        if showingDetails {
            OnboardingCloudBackupDetailsStepView(
                onEnable: onEnable,
                onSkip: { showingDetails = false },
                context: .hardwareImport
            )
        } else {
            OnboardingHardwareImportCloudBackupChoiceView(
                onEnable: { showingDetails = true },
                onSkip: onSkip
            )
        }
    }
}

private struct OnboardingCloudBackupDetailsStepView: View {
    @State private var backupManager = CloudBackupManager.shared

    let onEnable: () -> Void
    let onSkip: () -> Void
    let context: CloudBackupEnableOnboardingContext

    private var screen: CloudBackupScreen {
        backupManager.screen
    }

    private var verificationState: CloudBackupVerificationState? {
        screen.verification?.state
    }

    private var onboardingMessage: String? {
        if case .unsupportedProvider = screen.configured?.passkeyCard {
            return String(localized: "This passkey provider did not confirm PRF support for Cloud Backup. Try Apple Passwords (iCloud Keychain) or another supported provider such as 1Password.")
        }

        if let outcome = screen.enableSheetOutcome {
            return outcome.message
        }

        guard case let .failed(failure) = verificationState else { return nil }
        return failure.localizedMessage
    }

    /// the overlay shows while Cove works on Enable or on the verification that finishes it
    private var isWorking: Bool {
        switch verificationState {
        case .running, .awaitingUploadConfirmation:
            true
        default:
            screen.enableFlow?.isWorking ?? false
        }
    }

    private var needsManualPasskeyConfirmation: Bool {
        screen.pausedEnable != nil
    }

    private var primaryAction: CloudBackupScreenAction {
        onboardingCloudBackupPrimaryAction(screen: screen)
    }

    private var primaryButtonTitle: String {
        switch primaryAction {
        case .verify: "Try Again"
        case .confirmSavedPasskey: "Confirm Passkey"
        default: "Enable Cloud Backup"
        }
    }

    private func handleEnableTap() {
        switch primaryAction {
        case .verify:
            backupManager.dispatch(action: .startVerification(.onboarding))
        case .confirmSavedPasskey:
            backupManager.dispatch(action: .confirmSavedPasskey)
        default:
            onEnable()
        }
    }

    private func handleSkipTap() {
        // Cancel here skips Cloud Backup, so it ends a paused Enable when Rust offers its Discard;
        // otherwise it only leaves
        if needsManualPasskeyConfirmation, screen.actions.isAvailable(action: .discardPendingEnable) {
            backupManager.dispatch(action: .discardPendingEnableCloudBackup)
        }

        onSkip()
    }

    var body: some View {
        ZStack {
            CloudBackupEnableOnboardingView(
                onEnable: handleEnableTap,
                onCancel: handleSkipTap,
                message: onboardingMessage,
                isBusy: isWorking,
                primaryAvailability: screen.actions.availability(action: primaryAction),
                context: context,
                primaryButtonTitle: primaryButtonTitle
            )

            if isWorking {
                CloudBackupEnableBusyOverlay(
                    enableFlow: screen.enableFlow,
                    verificationPresentation: screen.verification?.presentation ?? .hidden(source: nil)
                )
            }
        }
    }
}

/// The intent the Cloud Backup step's primary button sends for `screen`
///
/// An Enable paused on its saved passkey goes on only once the user confirms that passkey, so the
/// button confirms it instead of starting another Enable
func onboardingCloudBackupPrimaryAction(screen: CloudBackupScreen) -> CloudBackupScreenAction {
    if case .failed = screen.verification?.state { return .verify }
    if screen.pausedEnable != nil { return .confirmSavedPasskey }
    return .enable
}

func isOnboardingCloudBackupEnableCompletion(_ context: CloudBackupEnableContext) -> Bool {
    context.verificationSource == .onboarding
}

func shouldCompleteOnboardingCloudBackupFromPersistedState(
    _ readiness: CloudBackupOnboardingCompletionReadiness
) -> Bool {
    readiness == .ready
}

struct OnboardingCloudBackupSuccessView: View {
    let onContinue: () -> Void

    var body: some View {
        VStack(spacing: 0) {
            Spacer(minLength: 0)

            OnboardingStatusHero(
                systemImage: "checkmark",
                tint: .lightGreen,
                fillColor: Color.lightGreen.opacity(0.12),
                iconSize: 26
            )

            Spacer()
                .frame(height: 36)

            Text("Cloud Backup enabled")
                .font(OnboardingRecoveryTypography.compactTitle)
                .uiTestTruncationProbe()
                .foregroundStyle(.white)
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.horizontal, 24)

            Spacer()
                .frame(height: 12)

            Text("Cove can finish confirming cloud visibility in the background.")
                .font(OnboardingRecoveryTypography.body)
                .uiTestTruncationProbe()
                .foregroundStyle(.coveLightGray.opacity(0.74))
                .multilineTextAlignment(.center)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.horizontal, 24)

            Spacer(minLength: 0)

            Button(action: onContinue) {
                Text("Continue").uiTestTruncationProbe()
            }
            .buttonStyle(OnboardingPrimaryButtonStyle())
            .padding(.horizontal, 24)

            Spacer()
                .frame(height: 28)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .onboardingRecoveryBackground()
    }
}

private struct OnboardingSoftwareImportCloudBackupChoiceView: View {
    let onEnable: () -> Void
    let onSkip: () -> Void

    var body: some View {
        OnboardingPromptScreen(
            icon: "icloud.and.arrow.up",
            title: "Protect this wallet with Cloud Backup?",
            subtitle: "Cloud Backup makes it easier to recover this wallet if you lose this device."
        ) {
            VStack(spacing: 14) {
                VStack(alignment: .leading, spacing: 14) {
                    Text(
                        "Your wallet backup is end-to-end encrypted before it leaves your device, stored in iCloud, and locked with a passkey only you control."
                    )
                    .font(.footnote)
                    .foregroundStyle(.coveLightGray.opacity(0.78))
                    .fixedSize(horizontal: false, vertical: true)

                    Text("You can skip this now and enable it later from Settings.")
                        .font(.footnote)
                        .foregroundStyle(.coveLightGray.opacity(0.64))
                        .fixedSize(horizontal: false, vertical: true)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(18)
                .background(
                    RoundedRectangle(cornerRadius: 18, style: .continuous)
                        .fill(Color.duskBlue.opacity(0.5))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 18, style: .continuous)
                        .stroke(Color.coveLightGray.opacity(0.14), lineWidth: 1)
                )

                Button("Enable Cloud Backup", action: onEnable)
                    .buttonStyle(OnboardingPrimaryButtonStyle())

                Button("Not Now", action: onSkip)
                    .buttonStyle(OnboardingSecondaryButtonStyle())
            }
        }
    }
}

struct OnboardingHardwareImportCloudBackupChoiceView: View {
    let onEnable: () -> Void
    let onSkip: () -> Void

    var body: some View {
        OnboardingPromptScreen(
            icon: "icloud.and.arrow.up",
            title: "Protect this hardware wallet with Cloud Backup?",
            subtitle:
            "Cloud Backup makes it easier to restore this wallet's configuration and labels if you lose this device."
        ) {
            VStack(spacing: 14) {
                VStack(alignment: .leading, spacing: 14) {
                    Text(
                        "This backs up the imported hardware wallet configuration and labels stored in Cove so you can restore this wallet view later."
                    )
                    .font(.footnote)
                    .foregroundStyle(.coveLightGray.opacity(0.78))
                    .fixedSize(horizontal: false, vertical: true)

                    Text(
                        "Enabling this also turns on Cloud Backup for Cove more broadly, so compatible wallets you create later, as well as wallet labels, will be backed up."
                    )
                    .font(.footnote)
                    .foregroundStyle(.coveLightGray.opacity(0.72))
                    .fixedSize(horizontal: false, vertical: true)

                    Text("This does not back up your hardware wallet seed or private keys.")
                        .font(.footnote.weight(.semibold))
                        .foregroundStyle(.white.opacity(0.86))
                        .fixedSize(horizontal: false, vertical: true)

                    Text("You can skip this now and enable it later from Settings.")
                        .font(.footnote)
                        .foregroundStyle(.coveLightGray.opacity(0.64))
                        .fixedSize(horizontal: false, vertical: true)
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(18)
                .background(
                    RoundedRectangle(cornerRadius: 18, style: .continuous)
                        .fill(Color.duskBlue.opacity(0.5))
                )
                .overlay(
                    RoundedRectangle(cornerRadius: 18, style: .continuous)
                        .stroke(Color.coveLightGray.opacity(0.14), lineWidth: 1)
                )

                Button("Enable Cloud Backup", action: onEnable)
                    .buttonStyle(OnboardingPrimaryButtonStyle())

                Button("Not Now", action: onSkip)
                    .buttonStyle(OnboardingSecondaryButtonStyle())
            }
        }
    }
}

struct OnboardingExchangeFundingView: View {
    let walletId: WalletId?
    let onContinue: () -> Void

    @State private var walletLoadingError: Error?

    var body: some View {
        if let walletId {
            WalletManagerHost(walletId: walletId, loading: {
                if walletLoadingError != nil {
                    OnboardingExchangeFundingContent(
                        initialErrorMessage: String(localized: "The new wallet could not be loaded. Please try again."),
                        onContinue: onContinue
                    )
                } else {
                    OnboardingExchangeFundingContent(onContinue: onContinue)
                }
            }, onError: { error in
                Log.error("Unable to load wallet for onboarding funding: \(error)")
                walletLoadingError = error
            }) { manager in
                OnboardingExchangeFundingContent(manager: manager, onContinue: onContinue)
            }
        } else {
            OnboardingExchangeFundingContent(
                initialErrorMessage: String(localized: "The new wallet could not be loaded. Please try again."),
                onContinue: onContinue
            )
        }
    }
}

private struct OnboardingExchangeFundingContent: View {
    let manager: WalletManager?
    let initialErrorMessage: String?
    let onContinue: () -> Void

    @State private var addressInfo: AddressInfo?
    @State private var errorMessage: String?
    @State private var didCopyAddress = false
    @State private var copyResetTask: Task<Void, Never>?
    private let pasteboard = UIPasteboard.general

    init(
        manager: WalletManager? = nil,
        initialErrorMessage: String? = nil,
        onContinue: @escaping () -> Void
    ) {
        self.manager = manager
        self.initialErrorMessage = initialErrorMessage
        self.onContinue = onContinue
    }

    private var displayedErrorMessage: String? {
        errorMessage ?? initialErrorMessage
    }

    var body: some View {
        OnboardingExchangeFundingBody(
            displayedErrorMessage: displayedErrorMessage,
            addressInfo: addressInfo,
            didCopyAddress: didCopyAddress,
            onCopyAddress: copyAddress,
            onContinue: onContinue
        )
        .task(id: manager.map(ObjectIdentifier.init)) {
            await loadAddress()
        }
    }

    private func loadAddress() async {
        guard let manager else { return }

        await MainActor.run {
            addressInfo = nil
            errorMessage = nil
        }

        do {
            let address = try await manager.firstAddress()
            await MainActor.run {
                addressInfo = address
            }
        } catch {
            await MainActor.run {
                Log.error("Unable to load onboarding funding address: \(error)")
                errorMessage = String(localized: "Unable to load the deposit address. Please try again.")
            }
        }
    }

    private func copyAddress(_ addressInfo: AddressInfo) {
        pasteboard.string = addressInfo.addressUnformatted()

        withAnimation {
            didCopyAddress = true
        }

        Task { @MainActor in
            await FloaterPopup(text: String(localized: "Address Copied"))
                .dismissAfter(2)
                .present()
        }

        copyResetTask?.cancel()
        copyResetTask = Task { @MainActor in
            try? await Task.sleep(nanoseconds: 2_000_000_000)
            guard !Task.isCancelled else { return }

            withAnimation {
                didCopyAddress = false
            }
        }
    }
}

private struct OnboardingExchangeFundingBody: View {
    let displayedErrorMessage: String?
    let addressInfo: AddressInfo?
    let didCopyAddress: Bool
    let onCopyAddress: (AddressInfo) -> Void
    let onContinue: () -> Void

    var body: some View {
        VStack(spacing: 0) {
            ScrollView {
                VStack(spacing: 24) {
                    VStack(spacing: 12) {
                        Text("Your wallet is ready to fund")
                            .font(.system(size: 34, weight: .semibold))
                            .foregroundStyle(.white)
                            .frame(maxWidth: .infinity, alignment: .leading)

                        Text(
                            "Move your Bitcoin off the exchange and into the wallet you now control."
                        )
                        .font(.footnote)
                        .foregroundStyle(.coveLightGray.opacity(0.74))
                        .frame(maxWidth: .infinity, alignment: .leading)
                    }

                    if let displayedErrorMessage {
                        OnboardingInlineMessage(text: displayedErrorMessage)
                    } else if let addressInfo {
                        OnboardingExchangeFundingAddress(
                            addressInfo: addressInfo,
                            didCopyAddress: didCopyAddress,
                            onCopyAddress: onCopyAddress
                        )
                    } else {
                        OnboardingExchangeFundingLoading()
                    }
                }
                .padding(.horizontal, 24)
                .padding(.top, 32)
            }

            VStack(spacing: 14) {
                Button("Continue", action: onContinue)
                    .buttonStyle(OnboardingPrimaryButtonStyle())
            }
            .padding(.horizontal, 24)
            .padding(.bottom, 24)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .onboardingRecoveryBackground()
    }
}

private struct OnboardingExchangeFundingAddress: View {
    let addressInfo: AddressInfo
    let didCopyAddress: Bool
    let onCopyAddress: (AddressInfo) -> Void

    var body: some View {
        VStack(spacing: 18) {
            OnboardingAddressQr(address: addressInfo.addressUnformatted())

            VStack(alignment: .leading, spacing: 8) {
                Text("Deposit address")
                    .font(.caption.weight(.semibold))
                    .foregroundStyle(.coveLightGray.opacity(0.72))

                Text(addressString: addressInfo.addressUnformatted())
                    .font(.body)
                    .foregroundStyle(.white)
                    .textSelection(.enabled)
            }
            .frame(maxWidth: .infinity, alignment: .leading)
            .padding(18)
            .background(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .fill(Color.duskBlue.opacity(0.48))
            )
            .overlay(
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .stroke(Color.coveLightGray.opacity(0.15), lineWidth: 1)
            )

            Button(
                didCopyAddress ? "Copied" : "Copy Address",
                action: { onCopyAddress(addressInfo) }
            )
            .buttonStyle(OnboardingSecondaryButtonStyle())
        }
    }
}

private struct OnboardingExchangeFundingLoading: View {
    var body: some View {
        VStack(spacing: 12) {
            ProgressView()
                .tint(.white)

            Text("Loading deposit address")
                .font(.body)
                .foregroundStyle(.white)
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 48)
    }
}

struct OnboardingWordCard: View {
    let index: Int
    let word: String

    var body: some View {
        HStack(spacing: 10) {
            Text(verbatim: "\(index)")
                .font(.caption.weight(.semibold))
                .foregroundStyle(Color.btnGradientLight)
                .frame(width: 24)

            Text(verbatim: word)
                .font(.system(.callout, design: .monospaced).weight(.medium))
                .foregroundStyle(.white)

            Spacer()
        }
        .padding(14)
        .background(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .fill(Color.duskBlue.opacity(0.5))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 14, style: .continuous)
                .stroke(Color.coveLightGray.opacity(0.15), lineWidth: 1)
        )
    }
}

struct OnboardingAddressQr: View {
    let address: String

    private func generateQr(from string: String) -> UIImage {
        let data = Data(string.utf8)
        let filter = CIFilter.qrCodeGenerator()
        filter.setValue(data, forKey: "inputMessage")
        filter.setValue("M", forKey: "inputCorrectionLevel")

        let transform = CGAffineTransform(scaleX: 10, y: 10)
        let context = CIContext()

        guard let outputImage = filter.outputImage?.transformed(by: transform),
              let cgImage = context.createCGImage(outputImage, from: outputImage.extent)
        else {
            return UIImage(systemName: "xmark.circle") ?? UIImage()
        }

        return UIImage(cgImage: cgImage)
    }

    var body: some View {
        Image(uiImage: generateQr(from: address))
            .interpolation(.none)
            .resizable()
            .scaledToFit()
            .padding(12)
            .background(Color.white)
            .clipShape(RoundedRectangle(cornerRadius: 18, style: .continuous))
            .frame(maxWidth: 320)
            .frame(maxWidth: .infinity)
    }
}
