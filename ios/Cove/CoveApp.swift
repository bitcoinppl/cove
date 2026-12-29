//
//  CoveApp.swift
//  Cove
//
//  Created by Praveen Perera  on 6/17/24.
//

import MijickPopups
import SwiftUI

extension EnvironmentValues {
    @Entry var navigate: (Route) -> Void = { _ in }

    /// Safe area insets of the scene's root view, injected by `capturesSafeAreaInsets()`
    @Entry var safeAreaInsets = EdgeInsets()
}

extension View {
    /// Captures this view's safe area insets from SwiftUI geometry and injects them as
    /// `\.safeAreaInsets` for the views below it
    func capturesSafeAreaInsets() -> some View {
        modifier(SafeAreaInsetsCapture())
    }
}

/// Reads the insets from layout instead of asking UIKit while SwiftUI updates its graph; the #941
/// watchdog stack shows that UIKit read re-entering the graph through the status bar
private struct SafeAreaInsetsCapture: ViewModifier {
    @State private var insets = EdgeInsets()

    func body(content: Content) -> some View {
        content
            .background {
                // read inside a container that ignores the keyboard, which keeps its height out of
                // the bottom inset so showing it doesn't update every reader; reading on the
                // ignoring view itself still includes the keyboard
                Color.clear
                    .onGeometryChange(for: EdgeInsets.self, of: \.safeAreaInsets) { insets = $0 }
                    .ignoresSafeArea(.keyboard)
            }
            .environment(\.safeAreaInsets, insets)
    }
}

struct CoveApplicationDependencies {
    let keychain: KeychainAccess
    let device: DeviceAccess
    let connectivity: any LifecycleConnectivityAccess
    let passkey: PasskeyProvider
    let cloudStorage: CloudStorageAccess

    static func production() -> Self {
        Self(
            keychain: KeychainAccessor(),
            device: DeviceAccesor(),
            connectivity: CloudConnectivityMonitor.shared,
            passkey: PasskeyProviderImpl(),
            cloudStorage: CloudStorageAccessImpl()
        )
    }

    func install() {
        _ = Keychain(keychain: keychain)
        _ = Device(device: device)
        _ = Connectivity(connectivity: connectivity)
        _ = PasskeyAccess(provider: passkey)
        _ = CloudStorage(cloudStorage: cloudStorage)
    }
}

enum StartupBootstrapFailure: Equatable {
    case catastrophicRecovery
    case recoveryRequired
    case keychainUnavailable(String)
    case fatal(String)
}

let startupRecoveryContinuationMessage =
    "Cove saved your restore progress. Select Continue to finish the wallet restore."

let startupKeychainUnavailableMessage =
    "Cove couldn't read its keys from the keychain. Unlock your device, then select Try Again."

func classifyBootstrapFailure(_ error: Error) -> StartupBootstrapFailure {
    if case AppInitError.DatabaseKeyMismatch = error {
        return .catastrophicRecovery
    }

    if case AppInitError.RecoveryRequired = error {
        return .recoveryRequired
    }

    if case AppInitError.KeychainUnavailable = error {
        return .keychainUnavailable(error.localizedDescription)
    }

    if case AppInitError.AlreadyCalled = error {
        return .fatal("App initialization error. Please force-quit and restart.")
    }

    if case AppInitError.Cancelled = error {
        return .fatal(
            "App startup timed out. Please force-quit and try again.\n\nPlease contact feedback@covebitcoinwallet.com"
        )
    }

    return .fatal(error.localizedDescription)
}

struct CoveApplicationRoot: View {
    enum StartupState {
        case loading
        case ready(AppManager, AuthManager)
        case onboarding(AppManager, AuthManager, OnboardingManager)
        case catastrophicError
        case recoveryRequired
        case keychainUnavailable(String)
        case fatalError(String)
    }

    @State private var startupState: StartupState = .loading
    @State private var externalRequests = ExternalRequestInbox()
    @State private var bdkMigrationWarning: String?
    @State private var showBackupCheckFailure = false
    @State private var bootstrapRequestID = 0

    private let connectivity: any LifecycleConnectivityAccess

    init(dependencies: CoveApplicationDependencies) {
        connectivity = dependencies.connectivity
        dependencies.install()
        Self.excludeDataDirFromBackup(logFailure: false)
    }

    private static func excludeDataDirFromBackup(logFailure: Bool) {
        let path = rootDataDirPath()
        var url = URL(fileURLWithPath: path, isDirectory: true)
        do {
            var values = URLResourceValues()
            values.isExcludedFromBackup = true
            try url.setResourceValues(values)
        } catch {
            if logFailure {
                Log.error("Failed to set isExcludedFromBackup on data dir: \(error)")
            }
        }
    }

    var body: some View {
        startupContent
            .capturesSafeAreaInsets()
            .onOpenURL { externalRequests.receive(ExternalRequest($0)) }
            .task(id: bootstrapRequestID) {
                await runBootstrap()
            }
            .alert(
                "Encryption Migration Issue",
                isPresented: Binding(
                    get: { bdkMigrationWarning != nil },
                    set: { if !$0 { bdkMigrationWarning = nil } }
                )
            ) {
                Button("OK") { bdkMigrationWarning = nil }
            } message: {
                Text(
                    "Some wallet databases couldn't be encrypted. Your wallets still work and encryption will retry on next launch.\n\nIf this persists, please contact feedback@covebitcoinwallet.com"
                )
            }
    }
}

extension CoveApplicationRoot {
    @MainActor
    private func runBootstrap() async {
        do {
            let warning = try await bootstrapWithTimeout()
            completeBootstrap(warning: warning)
        } catch {
            handleBootstrapError(error)
        }
    }

    @ViewBuilder
    private var startupContent: some View {
        switch startupState {
        case .loading:
            CoverView(errorMessage: nil)
        case let .ready(app, auth):
            CoveMainView(app: app, auth: auth)
                .modifier(ExternalRequestHandoff(inbox: externalRequests, auth: auth))
        case let .onboarding(app, auth, manager):
            OnboardingContainer(manager: manager, auth: auth) {
                startupState = .ready(app, auth)
                startBackupIntegrityCheck()
            }
        case .catastrophicError:
            CatastrophicErrorView(
                onRestoreFromCloud: {
                    restoreAfterCloudCheck()
                },
                onWipeOnly: {
                    resetCatastrophicRecoveryStateAndRebootstrap()
                }
            )
            .alert("Cove could not verify the backup. Local data was kept.", isPresented: $showBackupCheckFailure) {
                Button("OK", role: .cancel) {}
            }
        case .recoveryRequired:
            StartupRecoveryView(onContinue: continueBootstrapRecovery)
        case let .keychainUnavailable(errorDescription):
            StartupRecoveryView(
                systemImage: "lock.fill",
                title: "Keychain Locked",
                message: startupKeychainUnavailableMessage,
                actionTitle: "Try Again",
                footer: "If this keeps happening, contact feedback@covebitcoinwallet.com for help",
                diagnosticsMessage: errorDescription,
                onContinue: retryBootstrapAfterKeychainUnavailable
            )
            // keychain items become readable once the device unlocks, so retry without a tap
            .onReceive(
                NotificationCenter.default.publisher(
                    for: UIApplication.protectedDataDidBecomeAvailableNotification
                )
            ) { _ in
                retryBootstrapAfterKeychainUnavailable()
            }
        case let .fatalError(message):
            CoverView(errorMessage: message)
        }
    }

    private func continueBootstrapRecovery() {
        startupState = .loading

        // preserve local data and markers so the next bootstrap can continue recovery
        rebootstrap()
    }

    private func retryBootstrapAfterKeychainUnavailable() {
        guard case .keychainUnavailable = startupState else { return }
        startupState = .loading

        // the keychain failed before storage was touched, so a clean bootstrap is safe to rerun
        rebootstrap()
    }

    private func restoreAfterCloudCheck() {
        startupState = .loading
        Task { @MainActor in
            do {
                try await resetLocalDataForCloudRestore()
                rebootstrap()
            } catch CatastrophicRecoveryError.BackupNotVerified {
                startupState = .catastrophicError
                showBackupCheckFailure = true
            } catch {
                Log.error("[STARTUP] failed to reset local data for cloud restore")
                startupState = .fatalError(
                    String(localized: "Cove couldn't reset local data. Please contact feedback@covebitcoinwallet.com.")
                )
            }
        }
    }

    private func resetCatastrophicRecoveryStateAndRebootstrap() {
        startupState = .loading

        do {
            try resetLocalDataForCatastrophicRecovery()
            rebootstrap()
        } catch {
            Log.error("[STARTUP] failed to reset local data for catastrophic recovery: \(error)")
            startupState = .fatalError(
                String(localized: "Cove couldn't reset local data. Please contact feedback@covebitcoinwallet.com.")
            )
        }
    }

    private func bootstrapWithTimeout() async throws -> String? {
        try await withThrowingTaskGroup(of: BootstrapResult.self) { group in
            group.addTask { try await .completed(warning: bootstrap()) }
            group.addTask { try await self.bootstrapWatchdog() }

            guard let result = try await group.next() else { throw BootstrapTimeoutError() }
            group.cancelAll()

            switch result {
            case let .completed(warning): return warning
            case .timedOut: throw BootstrapTimeoutError()
            }
        }
    }

    /// Adaptive timeout watchdog — extends timeout when migration is detected
    private func bootstrapWatchdog() async throws -> BootstrapResult {
        let startTime = ContinuousClock.now
        var migrationDetected = false

        while !Task.isCancelled {
            try await Task.sleep(for: .milliseconds(66))

            if !migrationDetected {
                let step = bootstrapProgress()
                if step.isMigrationInProgress() {
                    migrationDetected = true
                } else if let progress = activeMigration()?.progress(), progress.total > 0 {
                    migrationDetected = true
                }
            }

            let elapsed = ContinuousClock.now - startTime
            // shorter timeout since iOS hardware is more uniform
            let timeout: Duration = migrationDetected ? .seconds(20) : .seconds(10)
            if elapsed >= timeout {
                Log.warn("[STARTUP] watchdog firing after \(elapsed) (timeout=\(timeout), migration=\(migrationDetected))")
                cancelBootstrap()
                return .timedOut
            }
        }
        return .timedOut
    }

    private func handleBootstrapError(_ error: Error) {
        if error is BootstrapTimeoutError {
            let step = bootstrapProgress()
            if step == .complete {
                Log.warn("[STARTUP] bootstrap completed despite timeout — migration warning (if any) was lost and will retry on next launch")
                completeBootstrap()
            } else {
                Log.error("[STARTUP] bootstrap timed out, last step: \(step)")
                startupState = .fatalError(
                    String(localized: "App startup timed out. Please force-quit and try again.\n\nPlease contact feedback@covebitcoinwallet.com")
                )
            }
        } else if error is CancellationError {
            Log.info("[STARTUP] bootstrap task cancelled (app lifecycle)")
        } else {
            let step = bootstrapProgress()
            if step == .complete {
                Log.warn("[STARTUP] bootstrap completed despite error — treating as success")
                completeBootstrap()
            } else {
                let failure = classifyBootstrapFailure(error)
                switch failure {
                case .catastrophicRecovery:
                    Log.error("[STARTUP] database encryption key mismatch")
                    startupState = .catastrophicError
                case .recoveryRequired:
                    Log.error("[STARTUP] wallet restore recovery required at step: \(step)")
                    startupState = .recoveryRequired
                case let .keychainUnavailable(errorDescription):
                    Log.error("[STARTUP] keychain unreadable at step: \(step), error: \(error)")
                    startupState = .keychainUnavailable(errorDescription)
                case let .fatal(message):
                    Log.error("[STARTUP] bootstrap failed at step: \(step), error: \(error)")
                    startupState = .fatalError(message)
                }
            }
        }
    }

    private func completeBootstrap(warning: String? = nil) {
        Log.info("[STARTUP] completeBootstrap called")

        #if DEBUG
            // before AppManager reads the selected network and node from the database
            Self.applyUiTestNodeOverrideIfRequested()
        #endif

        // unconditional initialization — everything ready before any user interaction
        initializeApp()
        Self.excludeDataDirFromBackup(logFailure: true)
        let appManager = AppManager.shared
        appManager.asyncRuntimeReady = true
        connectivity.start()
        CloudBackupManager.shared.rust.syncPersistedState()
        CloudBackupManager.shared.rust.startBackgroundInventoryDiscovery()
        self.bdkMigrationWarning = warning
        startInitData(appManager)

        if appManager.needsOnboarding {
            Log.info("[STARTUP] entering onboarding flow")
            self.startupState = .onboarding(
                appManager,
                AuthManager.shared,
                OnboardingManager(app: appManager)
            )
        } else {
            Log.info("[STARTUP] going to ready state")
            self.startupState = .ready(appManager, AuthManager.shared)
            startBackupIntegrityCheck()
        }
    }

    #if DEBUG
        /// Selects Signet and a custom Esplora node when a UI test passes `COVE_UI_TEST_ESPLORA_URL`
        ///
        /// Onboarding can't reach Settings before a wallet exists, so the UTXO lock UI tests use this
        /// to point a fresh install at the fake node before importing their funded wallet. A URL that
        /// can't be applied crashes the app so the test fails here instead of scanning mainnet
        private static func applyUiTestNodeOverrideIfRequested() {
            guard let url = ProcessInfo.processInfo.environment["COVE_UI_TEST_ESPLORA_URL"] else { return }

            do {
                try Database().globalConfig().setSelectedNetwork(network: .signet)

                // the selector reads the selected network when created, so make it after switching
                let node = try NodeSelector().parseCustomNode(url: url, apiType: .esplora, enteredName: "")
                try Database().globalConfig().setSelectedNode(node: node)
                Log.info("[STARTUP] UI test selected Signet and custom Esplora node \(node.url)")
            } catch {
                fatalError("COVE_UI_TEST_ESPLORA_URL '\(url)' could not be applied: \(error)")
            }
        }
    #endif

    /// Re-bootstrap after recovery (Start Fresh / Wipe / Cloud Restore)
    private func rebootstrap() {
        resetBootstrapForRestore()
        bootstrapRequestID += 1
    }

    /// Non-blocking — initData preloads caches and prices but is not required for core functionality
    private func startInitData(_ appManager: AppManager) {
        Task {
            await appManager.rust.initData()
            Log.info("[STARTUP] initData completed")
        }
    }

    /// Background check that cloud backup files and keychain master key are intact
    private func startBackupIntegrityCheck() {
        Task {
            CloudBackupManager.shared.rust.resumePendingCloudUploadVerification()

            let isICloudAvailable = await MainActor.run { FileManager.default.ubiquityIdentityToken != nil }
            guard isICloudAvailable else { return }

            let issues = await CloudBackupManager.shared.rust.verifyBackupIntegrity()
            if !issues.isEmpty { Log.error("[STARTUP] backup integrity issues: \(issues)") }
        }
    }
}

private enum BootstrapResult {
    case completed(warning: String?)
    case timedOut
}

private struct BootstrapTimeoutError: LocalizedError {
    var errorDescription: String? {
        "bootstrap timed out"
    }
}
