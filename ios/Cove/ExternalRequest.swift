import SwiftUI

/// Where the app lock stood when a request reached Cove
///
/// SwiftUI hands a request over in a later update, and a credential can open the lock before then.
/// Comparing the credential count tells such a request from one made after the unlock
struct RequestArrival: Equatable {
    fileprivate let credentialUnlocks: UInt64

    static var now: Self {
        // a link can start the app, and before startup ends there is no auth manager and no
        // credential has opened the lock yet
        guard bootstrapProgress() == .complete else { return Self(credentialUnlocks: 0) }

        return Self(credentialUnlocks: AuthManager.shared.credentialUnlockGeneration)
    }
}

/// A link, file, QR code or NFC tag with where the app lock stood when it arrived
///
/// Make one in the callback that delivers the request, as making it records the arrival, and pass
/// it on whole. `ScanManager` takes nothing else, so no handoff can lose or renew the arrival
struct ExternalRequest<Payload>: Equatable {
    private let id = UUID()
    let payload: Payload
    let arrival: RequestArrival

    init(_ payload: Payload) {
        self.payload = payload
        arrival = .now
    }

    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.id == rhs.id
    }
}

/// The unlocked session a link, file or scan was allowed to act in
///
/// There is no way to make one while the app is locked, or for a request that a PIN or Face ID
/// unlock came after. Work that finishes later asks `isCurrent` before it acts, because the lock can
/// close, and open again, while the work runs
@MainActor
struct UnlockedSession {
    private let auth: AuthManager
    private let lockGeneration: UInt64
    private let credentialUnlockGeneration: UInt64

    init?(_ auth: AuthManager, arrival: RequestArrival) {
        guard auth.lockState == .unlocked else { return nil }

        // Face ID opens the lock while its prompt still keeps the app inactive, so a credential
        // since the arrival means the request waited behind the lock
        guard auth.credentialUnlockGeneration == arrival.credentialUnlocks else { return nil }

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

    @Binding var pending: ExternalRequest<URL>?
    let handle: @MainActor (ExternalRequest<URL>) -> Void

    private struct Readiness: Equatable {
        let request: ExternalRequest<URL>?
        let isActive: Bool
    }

    func body(content: Content) -> some View {
        content
            // a task starts after every onChange of the update that made the app active, one of
            // which opens the background lock on a quick return
            .task(id: Readiness(request: pending, isActive: phase == .active)) { decide() }
    }

    private func decide() {
        guard phase == .active, let request = pending else { return }

        pending = nil
        handle(request)
    }
}
