import SwiftUI

/// Where the app lock stood when a request reached Cove
///
/// SwiftUI hands a request over in a later update, and a credential can open the lock before then.
/// Comparing the credential count tells such a request from one made after the unlock, and the
/// session count tells whether anything since then ended its wait
struct RequestArrival: Equatable {
    fileprivate let credentialUnlocks: UInt64
    fileprivate let sessionGeneration: UInt64

    static var now: Self {
        // a link can start the app, and before startup ends there is no auth manager, whose counts
        // both start at zero
        guard bootstrapProgress() == .complete else { return Self(credentialUnlocks: 0, sessionGeneration: 0) }

        let auth = AuthManager.shared
        return Self(
            credentialUnlocks: auth.credentialUnlockGeneration,
            sessionGeneration: auth.sessionGeneration
        )
    }
}

/// A link, file, QR code or NFC tag with where the app lock stood when it arrived
///
/// Make one in the callback that delivers the request, as making it records the arrival, and pass
/// it on whole. `ScanManager` takes nothing else, so no handoff can lose or renew the arrival
struct ExternalRequest<Payload>: Equatable {
    let id = UUID()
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
/// unlock came after, which can only get a `ResumedSession`. Work that finishes later asks
/// `isCurrent` before it acts, because the lock can close, and open again, while the work runs
@MainActor
struct UnlockedSession {
    private let auth: AuthManager
    private let sessionGeneration: UInt64

    init?(_ auth: AuthManager, arrival: RequestArrival) {
        guard auth.lockState == .unlocked else { return nil }

        // Face ID opens the lock while its prompt still keeps the app inactive, so a credential
        // since the arrival means the request waited behind the lock
        guard auth.credentialUnlockGeneration == arrival.credentialUnlocks else { return nil }

        self.init(current: auth)
    }

    fileprivate init(current auth: AuthManager) {
        self.auth = auth
        sessionGeneration = auth.sessionGeneration
    }

    /// Whether the app is unlocked and has neither locked nor changed mode since
    ///
    /// Once false it stays false, as the count never goes back. It doesn't ask whether an app
    /// lock is set up now, because turning it off must not bring back a session a lock ended
    var isCurrent: Bool {
        auth.lockState == .unlocked && auth.sessionGeneration == sessionGeneration
    }
}

/// The session that a PIN or Face ID opened for a link that waited behind the lock
///
/// Only a request whose wait nothing else ended gets one. It is a type of its own because the user
/// never saw such a request arrive, so only a payment may go ahead without asking
@MainActor
struct ResumedSession {
    let unlocked: UnlockedSession

    fileprivate init(_ auth: AuthManager) {
        unlocked = UnlockedSession(current: auth)
    }
}

/// What the app lock says about a link or file at this moment
@MainActor
enum RequestAdmission {
    /// The app is unlocked and no credential came after the request
    case admitted(UnlockedSession)

    /// The request arrived behind the lock, and a credential for the same mode has opened it
    case resumed(ResumedSession)

    /// The lock the request arrived behind is still closed
    case locked

    /// Another lock, a mode switch, a wipe or a cancelled unlock came after the request
    case ended

    init(_ auth: AuthManager, arrival: RequestArrival) {
        if let session = UnlockedSession(auth, arrival: arrival) {
            self = .admitted(session)
        } else if auth.sessionGeneration != arrival.sessionGeneration {
            self = .ended
        } else if auth.lockState == .locked {
            self = .locked
        } else {
            self = .resumed(ResumedSession(auth))
        }
    }
}

/// Where the latest opened link or file stands
///
/// A newer one replaces it, and it is only ever in memory
enum ExternalRequestStage {
    case idle

    /// Waits for the foreground, where the app lock decides
    case arrived(ExternalRequest<URL>)

    /// Waits for the PIN or Face ID, having done nothing yet
    case awaitingUnlock(ExternalRequest<URL>)

    /// Waits for the user to confirm it, in the session the unlock opened
    case confirming(TaggedItem<UnconfirmedImport>)

    fileprivate var id: UUID? {
        switch self {
        case .idle: nil
        case let .arrived(request), let .awaitingUnlock(request): request.id
        case let .confirming(item): item.id
        }
    }
}

/// Carries an opened link or file from its arrival to the one time it acts
///
/// iOS delivers a link while the app is still inactive, before a quick return has opened the
/// background lock, so deciding on arrival would treat a request the user is allowed to make as one
/// that needs a credential. One that does need it waits, and every other end of that wait drops it.
/// The stage moves on before a request acts, so none acts twice
struct ExternalRequestHandoff: ViewModifier {
    @Environment(\.scenePhase) private var phase

    @Binding var stage: ExternalRequestStage
    let auth: AuthManager
    private let scanner = ScanManager.shared

    /// Everything that can move the stage on
    private struct Inputs: Equatable {
        let request: UUID?
        let isActive: Bool
        let lockState: LockState
        let sessionGeneration: UInt64
    }

    private var inputs: Inputs {
        Inputs(
            request: stage.id,
            isActive: phase == .active,
            lockState: auth.lockState,
            sessionGeneration: auth.sessionGeneration
        )
    }

    private var confirmation: Binding<TaggedItem<UnconfirmedImport>?> {
        let current: TaggedItem<UnconfirmedImport>? =
            if case let .confirming(item) = stage, item.item.isCurrent { item } else { nil }

        return Binding(
            get: { current },
            set: { item in
                guard item == nil, case .confirming = stage else { return }
                stage = .idle
            }
        )
    }

    func body(content: Content) -> some View {
        content
            // a task starts after every onChange of the update that made the app active, one of
            // which opens the background lock on a quick return
            .task(id: inputs) { advance() }
            .presentingAlertWhenIdle(confirmation, context: scanner)
    }

    private func advance() {
        switch stage {
        case .idle:
            return

        case let .arrived(request):
            guard phase == .active else { return }

            stage = .idle
            decide(request)

        case let .awaitingUnlock(request):
            resumeAfterUnlock(request)

        case let .confirming(item):
            if !item.item.isCurrent { stage = .idle }
        }
    }

    private func decide(_ request: ExternalRequest<URL>) {
        switch RequestAdmission(auth, arrival: request.arrival) {
        case let .admitted(session):
            scanner.handleOpenURL(request.payload, in: session)
        case let .resumed(session):
            resume(request, in: session)
        case .locked:
            stage = .awaitingUnlock(request)
        case .ended:
            Log.info("Dropped an external request because of the app lock")
        }
    }

    private func resumeAfterUnlock(_ request: ExternalRequest<URL>) {
        switch RequestAdmission(auth, arrival: request.arrival) {
        case .locked:
            return

        case let .resumed(session):
            // Face ID opens the lock while its prompt still keeps the app inactive
            guard phase == .active else { return }

            stage = .idle
            resume(request, in: session)

        // the lock opened without the credential the request waited for
        case .admitted, .ended:
            Log.info("Dropped a waiting external request because of the app lock")
            stage = .idle
        }
    }

    private func resume(_ request: ExternalRequest<URL>, in session: ResumedSession) {
        guard let item = scanner.resumeOpenURL(request.payload, in: session) else { return }

        stage = .confirming(TaggedItem(item))
    }
}
