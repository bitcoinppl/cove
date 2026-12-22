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
/// There is no way to make one while the app is locked, for a request that a PIN or Face ID unlock
/// came after, which can only get a `ResumedSession`, or for one whose session has ended. Work that
/// finishes later asks `isCurrent` before it acts, because the lock can close, and open again, while
/// the work runs
@MainActor
struct UnlockedSession {
    private let auth: AuthManager
    private let sessionGeneration: UInt64

    init?(_ auth: AuthManager, arrival: RequestArrival) {
        guard auth.lockState == .unlocked else { return nil }

        // Face ID opens the lock while its prompt still keeps the app inactive, so a credential
        // since the arrival means the request waited behind the lock
        guard auth.credentialUnlockGeneration == arrival.credentialUnlocks else { return nil }

        // a quick return opens the lock without a credential, and must not bring back a request that
        // a cancelled unlock, a mode switch or another lock ended
        guard auth.sessionGeneration == arrival.sessionGeneration else { return nil }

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
    /// The app is unlocked, and neither a credential nor the end of a session came after the request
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

/// The latest opened link or file, from its arrival to the one time it acts
///
/// The app root owns one, so a link outlives the views that startup swaps. A newer link replaces the
/// one it holds, and it is only ever in memory. iOS delivers a link while the app is still inactive,
/// before a quick return has opened the background lock, so deciding on arrival would treat a request
/// the user is allowed to make as one that needs a credential. One that does need it waits, and every
/// other end of that wait drops it. The stage moves on before a request acts, so none acts twice
@MainActor
@Observable
final class ExternalRequestInbox {
    enum Stage {
        case idle

        /// Waits for the foreground, where the app lock decides
        case arrived(ExternalRequest<URL>)

        /// Waits for the PIN or Face ID, having done nothing yet
        case awaitingUnlock(ExternalRequest<URL>)

        /// Waits for the user to confirm it, in the session the unlock opened
        case confirming(TaggedItem<UnconfirmedImport>)
    }

    private(set) var stage = Stage.idle

    /// the inbox exists before startup ends, and the scanner needs the app manager that startup makes
    private var scanner: ScanManager { .shared }

    /// Tells one held request from the next
    var id: UUID? {
        switch stage {
        case .idle: nil
        case let .arrived(request), let .awaitingUnlock(request): request.id
        case let .confirming(item): item.id
        }
    }

    /// The question to show, until its session ends
    var unconfirmed: TaggedItem<UnconfirmedImport>? {
        guard case let .confirming(item) = stage, item.item.isCurrent else { return nil }
        return item
    }

    func receive(_ request: ExternalRequest<URL>) {
        stage = .arrived(request)
    }

    /// Ends a question the user answered or dismissed
    ///
    /// SwiftUI also reports a dismissal when a newer link takes the question's place, so this takes
    /// the question's id and leaves anything newer alone
    func endQuestion(_ id: UUID) {
        guard case let .confirming(item) = stage, item.id == id else { return }

        stage = .idle
    }

    /// Takes the request as far as the app lock and the foreground now allow
    func advance(isActive: Bool, auth: AuthManager) {
        switch stage {
        case .idle:
            return

        case let .arrived(request):
            guard isActive else { return }

            stage = .idle
            decide(request, auth: auth)

        case let .awaitingUnlock(request):
            resumeAfterUnlock(request, isActive: isActive, auth: auth)

        case let .confirming(item):
            if !item.item.isCurrent { stage = .idle }
        }
    }

    private func decide(_ request: ExternalRequest<URL>, auth: AuthManager) {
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

    private func resumeAfterUnlock(_ request: ExternalRequest<URL>, isActive: Bool, auth: AuthManager) {
        switch RequestAdmission(auth, arrival: request.arrival) {
        case .locked:
            return

        case let .resumed(session):
            // Face ID opens the lock while its prompt still keeps the app inactive
            guard isActive else { return }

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

/// Moves an opened link or file on as the scene and the app lock change, and shows its question
struct ExternalRequestHandoff: ViewModifier {
    @Environment(\.scenePhase) private var phase

    let inbox: ExternalRequestInbox
    let auth: AuthManager

    /// Everything that can move the request on
    private struct Inputs: Equatable {
        let request: UUID?
        let isActive: Bool
        let lockState: LockState
        let sessionGeneration: UInt64
    }

    private var inputs: Inputs {
        Inputs(
            request: inbox.id,
            isActive: phase == .active,
            lockState: auth.lockState,
            sessionGeneration: auth.sessionGeneration
        )
    }

    private var question: Binding<TaggedItem<UnconfirmedImport>?> {
        let current = inbox.unconfirmed

        return Binding(
            get: { current },
            set: { item in
                if item == nil, let current { inbox.endQuestion(current.id) }
            }
        )
    }

    func body(content: Content) -> some View {
        content
            // a task starts after every onChange of the update that made the app active, one of
            // which opens the background lock on a quick return
            .task(id: inputs) { inbox.advance(isActive: phase == .active, auth: auth) }
            .presentingAlertWhenIdle(question, context: ScanManager.shared)
    }
}
