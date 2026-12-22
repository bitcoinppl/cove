//
//  CoveMainView.swift
//  Cove
//
//  Created by Praveen Perera on 6/17/24.
//

import SwiftUI

struct CoveMainView: View {
    @Environment(\.colorScheme) private var colorScheme
    @Environment(\.scenePhase) private var phase

    @State var app: AppManager
    @State var auth: AuthManager

    @State var id = UUID()
    @State var showCover: Bool = true
    @State var scannedCode: ExternalRequest<MultiFormat>? = .none

    private var presentationContext: CoveMainPresentationContext {
        CoveMainPresentationContext(app: app) { scannedCode = ExternalRequest($0) }
    }

    func onChangeRoute(_ old: [Route], _ new: [Route]) {
        // defer view identity reset to avoid ChildEnvironment propagation loop
        // during UIKit's parallax transition animation
        if !old.isEmpty, new.isEmpty {
            DispatchQueue.main.async { id = UUID() }
        }

        app.reconcileRouteOwnedManagers()
        app.dispatch(action: AppAction.updateRoute(routes: new))
    }

    func onChangeQr(
        _: ExternalRequest<MultiFormat>?, _ scannedCode: ExternalRequest<MultiFormat>?
    ) {
        Log.debug("[COVE APP ROOT] onChangeQr")
        guard let scannedCode else { return }
        app.sheetState = .none
        ScanManager.shared.handleMultiFormat(scannedCode)
    }

    func onChangeNfc(_: ExternalRequest<NfcMessage>?, _ scannedTag: ExternalRequest<NfcMessage>?) {
        Log.debug("[COVE APP ROOT] onChangeNfc")
        guard let scannedTag else { return }
        ScanManager.shared.handleNfcScan(scannedTag)
    }

    func handleScenePhaseChange(_ oldPhase: ScenePhase, _ newPhase: ScenePhase) {
        Log.debug(
            "[SCENE PHASE]: \(oldPhase) --> \(newPhase) && using biometrics: \(auth.isUsingBiometrics)"
        )

        if oldPhase == .active, newPhase != .active {
            app.hideSensitiveKeyTeleportReveals()
        }

        let privacy = ScenePhasePrivacyOutcome(
            ScenePhasePrivacyContext(
                oldPhase: oldPhase,
                newPhase: newPhase,
                isAuthEnabled: auth.isAuthEnabled,
                isNfcOperationActive: app.isNfcOperationActive
            )
        )

        unlockWhenAuthenticationIsDisabled()
        guard handleActivePhase(newPhase) else { return }

        handleBackgroundPhase(newPhase)
        applyPrivacy(privacy, isFirstReport: oldPhase == newPhase)
        handleReturningToActive(oldPhase, newPhase)
        leaveDecoyModeIfNeeded(newPhase)
    }

    private func unlockWhenAuthenticationIsDisabled() {
        guard !auth.isAuthEnabled else { return }

        auth.unlockIfAuthDisabled()
    }

    private func handleActivePhase(_ newPhase: ScenePhase) -> Bool {
        guard newPhase == .active else { return true }

        showCover = false
        app.endInitialScanBackgroundTask()
        guard app.asyncRuntimeReady else { return false }

        // iOS can close built-in Tor's local proxy while the app is suspended, so Tor reopens
        // before the refreshes go through it
        Task {
            await TorManager.shared.reopenIfClosed()
            app.dispatch(action: AppAction.updateFees)
            app.dispatch(action: AppAction.updateFiatPrices)
        }

        return true
    }

    private func handleBackgroundPhase(_ newPhase: ScenePhase) {
        guard newPhase == .background else { return }

        Log.debug("[scene] app going into background")
        app.isSidebarVisible = false
        app.beginInitialScanBackgroundTaskIfNeeded()
    }

    private func applyPrivacy(_ privacy: ScenePhasePrivacyOutcome, isFirstReport: Bool) {
        if privacy != ScenePhasePrivacyOutcome() {
            Log.debug("[scene] privacy: \(privacy)")
        }

        if privacy.showsCover { showCover = true }

        // an app that starts in the background is locked already, and locking it again would end the
        // wait of the link that started it
        if privacy.locks, !(isFirstReport && auth.lockState == .locked) {
            auth.lock(reason: .background)
        }

        if privacy.dismissesSheets {
            dismissPresentedViewControllers()
            UIApplication.shared.endEditing()
        }
    }

    private func dismissPresentedViewControllers() {
        UIApplication.shared.connectedScenes
            .compactMap { $0 as? UIWindowScene }
            .flatMap(\.windows)
            .forEach { window in
                window.rootViewController?.dismiss(animated: false)
            }
    }

    private func handleReturningToActive(_ oldPhase: ScenePhase, _ newPhase: ScenePhase) {
        guard auth.isAuthEnabled, oldPhase == .inactive, newPhase == .active else { return }

        // a quick return skips authentication, only for the lock leaving the foreground took
        auth.releaseBackgroundLockOnForeground()
        Log.debug("[ROOT][AUTH] foregrounded, lock state \(auth.lockState)")

        if auth.lockState == .unlocked { showCover = false }
    }

    private func leaveDecoyModeIfNeeded(_ newPhase: ScenePhase) {
        guard auth.isInDecoyMode(), newPhase == .active else { return }
        guard auth.type == .none || auth.type == .biometric else { return }

        auth.switchToMainMode()
    }

    private func navigate(to route: Route) {
        app.pushRoute(route)
    }

    private func resetViewIdentity() {
        id = UUID()
    }

    var body: some View {
        Group {
            if auth.wipePresentationState == .running {
                CoverView()
            } else {
                CloudBackupPresentationHost(app: app, auth: auth, isCoverPresented: showCover) {
                    CoveMainPresentedContent(
                        app: app,
                        auth: auth,
                        showCover: $showCover,
                        scannedCode: scannedCode,
                        id: id,
                        presentationContext: presentationContext,
                        navigate: navigate,
                        resetIdentity: resetViewIdentity,
                        onChangeRoute: onChangeRoute,
                        onChangeQr: onChangeQr,
                        onChangeNfc: onChangeNfc
                    )
                }
            }
        }
        .onChange(of: phase, initial: true, handleScenePhaseChange)
    }
}

private struct CoveMainPresentedContent: View {
    @Bindable var app: AppManager
    let auth: AuthManager
    @Binding var showCover: Bool
    let scannedCode: ExternalRequest<MultiFormat>?
    let id: UUID
    let presentationContext: CoveMainPresentationContext
    let navigate: (Route) -> Void
    let resetIdentity: () -> Void
    let onChangeRoute: ([Route], [Route]) -> Void
    let onChangeQr: (ExternalRequest<MultiFormat>?, ExternalRequest<MultiFormat>?) -> Void
    let onChangeNfc: (ExternalRequest<NfcMessage>?, ExternalRequest<NfcMessage>?) -> Void

    var body: some View {
        CoveLockedContent(app: app, auth: auth, showCover: $showCover)
            .id(id)
            .environment(\.navigate, navigate)
            .environment(app)
            .preferredColorScheme(app.colorScheme)
            .onChange(of: app.router.routes, onChangeRoute)
            .onChange(of: app.selectedNetwork) { resetIdentity() }
            .onChange(of: scannedCode, onChangeQr)
            .onChange(of: app.nfcReader.scannedTag, onChangeNfc)
            .presentingSheetAndAlert(
                sheet: $app.sheetState,
                sheetContext: presentationContext,
                alert: $app.alertState,
                alertContext: presentationContext
            )
    }
}

private struct CoveLockedContent: View {
    @Bindable var app: AppManager
    @Bindable var auth: AuthManager
    @Binding var showCover: Bool

    var body: some View {
        LockView(
            lockType: auth.type,
            isPinCorrect: isPinCorrect,
            showPin: false,
            lockState: auth.appLockState,
            onUnlock: handleUnlock,
            onCancel: auth.cancelUnlock
        ) {
            CoveNavigationContent(app: app)
        }
        .fullScreenCover(isPresented: $app.isLoading) {
            FullPageLoadingView().interactiveDismissDisabled(true)
        }
        .privacyCover(isPresented: showCover)
        .onChange(of: auth.lockState) { old, new in
            Log.warn("AUTH LOCK STATE CHANGED: \(old) --> \(new)")
        }
        .modifier(CoveWipePresentationModifier(auth: auth))
        .environment(app)
        .environment(auth)
    }

    private func isPinCorrect(_ pin: String) async -> Bool {
        await auth.handleAndReturnUnlockMode(pin) != .locked
    }

    private func handleUnlock(_: String) {
        showCover = false
    }
}

private struct CoveWipePresentationModifier: ViewModifier {
    @Bindable var auth: AuthManager

    func body(content: Content) -> some View {
        content
            .alert(
                WipePresentationState.failureTitle,
                isPresented: Binding(
                    get: { blockedAttempt != nil },
                    set: { _ in }
                )
            ) {
                if let attemptId = blockedAttempt {
                    Button("Retry") {
                        Task { await auth.retryWipe(attemptId) }
                    }
                    Button("Cancel", role: .cancel) {
                        auth.cancelWipe(attemptId)
                    }
                }
            } message: {
                Text(WipePresentationState.failureMessage)
            }
            .alert(
                WipePresentationState.failureTitle,
                isPresented: Binding(
                    get: {
                        auth.wipePresentationState == .failed
                    },
                    set: { presented in
                        if !presented { auth.clearWipeFailure() }
                    }
                )
            ) {
                Button("OK", role: .cancel) { auth.clearWipeFailure() }
            } message: {
                Text(WipePresentationState.failureMessage)
            }
    }

    private var blockedAttempt: ShutdownAttemptId? {
        if case let .shutdownBlocked(attemptId) = auth.wipePresentationState {
            return attemptId
        }

        return nil
    }
}

private struct CoveNavigationContent: View {
    @Bindable var app: AppManager

    var body: some View {
        SidebarContainer {
            NavigationStack(path: $app.navigationPath) {
                RouteView(app: app)
                    .navigationDestination(for: Route.self) { route in
                        RouteView(app: app, route: route)
                    }
                    .modifier(CoveSidebarToolbarModifier(app: app))
            }
            .modifier(ConditionalRouteTintModifier(route: app.router.routes.last))
        }
    }
}

private struct CoveSidebarToolbarModifier: ViewModifier {
    let app: AppManager

    func body(content: Content) -> some View {
        content.toolbar {
            ToolbarItem(placement: .navigationBarLeading) {
                CoveSidebarButton(app: app)
            }
        }
    }
}

private struct CoveSidebarButton: View {
    let app: AppManager

    var body: some View {
        Button {
            withAnimation {
                app.toggleSidebar()
            }
        } label: {
            Image(systemName: "line.horizontal.3")
                .modifier(
                    NavBarColorModifier(
                        route: app.currentRoute,
                        isPastHeader: app.isPastHeader
                    )
                )
        }
        .contentShape(Rectangle())
        .accessibilityIdentifier("app.sidebar.open")
    }
}
