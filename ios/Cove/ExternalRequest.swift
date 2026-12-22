import SwiftUI

/// The unlocked session a link, file or scan was allowed to act in
///
/// There is no way to make one while the app is locked. Work that finishes later asks `isCurrent`
/// before it acts, because the lock can close, and open again, while the work runs
@MainActor
struct UnlockedSession {
    private let auth: AuthManager
    private let lockGeneration: UInt64

    init?(_ auth: AuthManager) {
        guard auth.lockState == .unlocked else { return nil }

        self.auth = auth
        lockGeneration = auth.lockGeneration
    }

    /// Whether the app is unlocked and has not locked since
    var isCurrent: Bool {
        guard auth.lockState == .unlocked else { return false }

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

    private struct Readiness: Equatable {
        let url: URL?
        let isActive: Bool
    }

    func body(content: Content) -> some View {
        // a task starts after every onChange of the update that made the app active, one of which
        // opens the background lock on a quick return
        content.task(id: Readiness(url: pendingURL, isActive: phase == .active)) {
            guard phase == .active, let url = pendingURL else { return }

            pendingURL = nil
            handle(url)
        }
    }
}
