import SwiftUI

/// The unlocked session a link, file or scan was allowed to act in
///
/// There is no way to make one while the app is locked. Work that finishes later asks `isCurrent`
/// before it acts, because the lock can close, and open again, while the work runs
@MainActor
struct UnlockedSession {
    private let auth: AuthManager
    private let lockGeneration: UInt64
    private let credentialUnlockGeneration: UInt64

    init?(_ auth: AuthManager) {
        guard auth.lockState == .unlocked else { return nil }

        self.auth = auth
        lockGeneration = auth.lockGeneration
        credentialUnlockGeneration = auth.credentialUnlockGeneration
    }

    /// Whether the app is unlocked and has not locked since
    var isCurrent: Bool {
        guard auth.lockState == .unlocked else { return false }

        // a credential only ever opens a lock, so this holds even after the app lock is turned off
        guard auth.credentialUnlockGeneration == credentialUnlockGeneration else { return false }

        // leaving the app counts as a lock even with no app lock set up, which ends no session
        return auth.lockGeneration == lockGeneration || !auth.isAuthEnabled
    }
}

/// Holds an opened link or file until the app is in the foreground, then hands it over once
///
/// iOS delivers a link while the app is still inactive, before a quick return has opened the
/// background lock, so deciding on arrival would turn away a request the user is allowed to make.
/// The handler decides whether the app lock admits it. The request is gone either way, so one the
/// lock turned away never acts after a later unlock
struct ExternalRequestHandoff: ViewModifier {
    @Environment(\.scenePhase) private var phase

    @Binding var pendingURL: URL?
    let handle: @MainActor (URL) -> Void

    @State private var waiting: WaitingRequest?

    private var auth: AuthManager { .shared }

    private struct WaitingRequest: Equatable {
        let id = UUID()
        let url: URL
        let credentialUnlockGeneration: UInt64
    }

    private struct Readiness: Equatable {
        let request: WaitingRequest?
        let isActive: Bool
    }

    func body(content: Content) -> some View {
        content
            .onChange(of: pendingURL, initial: true) { receive() }
            // a task starts after every onChange of the update that made the app active, one of
            // which opens the background lock on a quick return
            .task(id: Readiness(request: waiting, isActive: phase == .active)) { decide() }
    }

    private func receive() {
        guard let url = pendingURL else { return }

        pendingURL = nil
        waiting = WaitingRequest(url: url, credentialUnlockGeneration: auth.credentialUnlockGeneration)
    }

    private func decide() {
        guard phase == .active, let request = waiting else { return }

        waiting = nil

        // Face ID opens the lock while its prompt still keeps the app inactive, so a credential
        // since the arrival means the request was made behind the lock
        guard auth.credentialUnlockGeneration == request.credentialUnlockGeneration else {
            Log.info("Ignored an external request because it arrived while the app was locked")
            return
        }

        handle(request.url)
    }
}
