@testable import Cove
import CoveCore
import SwiftUI
import XCTest

final class CloudBackupPresentationCoordinatorTests: XCTestCase {
    func testAFailedCloudOnlyOperationShowsItsOwnReason() {
        let failed = CloudOnlyOperation.failed(error: "Files are still loading")
        XCTAssertEqual(failed.message, "Files are still loading")
        XCTAssertTrue(failed.isFailure)

        let warning = CloudOnlyOperation.warning(message: "Labels were skipped", error: "raw")
        XCTAssertEqual(warning.message, "Labels were skipped")
        XCTAssertFalse(warning.isFailure)

        XCTAssertNil(CloudOnlyOperation.idle.message)
        XCTAssertNil(CloudOnlyOperation.operating(recordId: "record").message)
    }

    func testOnboardingPolicySuppressesVerificationPrompt() {
        let context = presentableContext(presentationPolicy: .onboarding)

        XCTAssertFalse(
            isCloudBackupPresentationPresentable(
                presentation: .verificationPrompt,
                context: context,
                hasBlockers: false
            )
        )
    }

    func testOnboardingPolicySuppressesMissingPasskeyReminder() {
        let context = presentableContext(presentationPolicy: .onboarding)

        XCTAssertFalse(
            isCloudBackupPresentationPresentable(
                presentation: .missingPasskeyReminder,
                context: context,
                hasBlockers: false
            )
        )
    }

    func testOnboardingPolicyAllowsEnablePrompts() {
        let context = presentableContext(presentationPolicy: .onboarding)

        XCTAssertTrue(
            isCloudBackupPresentationPresentable(
                presentation: .existingBackupFound(cloudBackupEnableContext(), nil),
                context: context,
                hasBlockers: false
            )
        )
        XCTAssertTrue(
            isCloudBackupPresentationPresentable(
                presentation: .passkeyChoice(.enable(cloudBackupEnableContext(), nil)),
                context: context,
                hasBlockers: false
            )
        )
    }

    func testVerificationFeedbackShowsOnlyUnlockedInMainMode() {
        let unlocked = CloudBackupPresentationContext(isUnlocked: true)
        XCTAssertTrue(unlocked.showsVerificationFeedback)

        var locked = unlocked
        locked.isUnlocked = false
        XCTAssertFalse(locked.showsVerificationFeedback, "feedback drew over the lock screen")

        var decoy = unlocked
        decoy.isInDecoyMode = true
        XCTAssertFalse(decoy.showsVerificationFeedback, "feedback showed in decoy mode")

        locked.presentationPolicy = .onboarding
        XCTAssertTrue(locked.showsVerificationFeedback, "onboarding has no app lock to wait for")
    }

    func testDecoyModeBlocksAllCloudBackupRootPresentations() {
        var context = presentableContext(presentationPolicy: .requiresUnlockedAuth)
        context.isInDecoyMode = true

        let presentations: [CloudBackupRootPresentation] = [
            .existingBackupFound(cloudBackupEnableContext(), nil),
            .backupFilesUnavailable(cloudBackupEnableContext()),
            .passkeyChoice(.enable(cloudBackupEnableContext(), nil)),
            .missingPasskeyReminder,
            .verificationPrompt,
        ]

        for presentation in presentations {
            XCTAssertFalse(
                isCloudBackupPresentationPresentable(
                    presentation: presentation,
                    context: context,
                    hasBlockers: false
                ),
                "decoy mode presented \(presentation)"
            )
        }

        context.isInDecoyMode = false
        XCTAssertTrue(
            isCloudBackupPresentationPresentable(
                presentation: .existingBackupFound(cloudBackupEnableContext(), nil),
                context: context,
                hasBlockers: false
            )
        )
    }

    func testNormalEnableOffersStartNewBackup() {
        let presentation = CloudBackupPasskeyChoicePresentation(
            intent: .enable(cloudBackupEnableContext(), nil)
        )

        XCTAssertEqual(presentation.choices.map(\.title), ["Use Existing Passkey", "Start a New Backup"])
        XCTAssertEqual(
            presentation.choices.map(\.action),
            [.acceptEnablePromptUseExisting, .acceptEnablePromptCreateNew]
        )
    }

    func testRepairPasskeyChoiceKeepsCreateNewPasskeyAction() {
        let presentation = CloudBackupPasskeyChoicePresentation(intent: .repairPasskey)

        XCTAssertEqual(presentation.choices.map(\.title), ["Use Existing Passkey", "Create New Passkey"])
        XCTAssertEqual(presentation.choices.map(\.action), [.repairPasskey, .repairPasskey])
        // both choices send Repair Passkey, so the second has its own identifier
        XCTAssertEqual(Set(presentation.choices.map(\.identifier)).count, 2)
    }

    func testNormalPolicyAllowsVerificationPromptWhenUnblocked() {
        let context = presentableContext(presentationPolicy: .requiresUnlockedAuth)

        XCTAssertTrue(
            isCloudBackupPresentationPresentable(
                presentation: .verificationPrompt,
                context: context,
                hasBlockers: false
            )
        )
    }

    func testUnsettledNavigationBlocksNewVerificationPrompt() {
        let context = presentableContext(
            isNavigationSettled: false,
            presentationPolicy: .requiresUnlockedAuth
        )

        XCTAssertFalse(
            isCloudBackupPresentationPresentable(
                presentation: .verificationPrompt,
                context: context,
                hasBlockers: false
            )
        )
    }

    @MainActor
    func testUnsettledNavigationQueuesNewVerificationPrompt() {
        let coordinator = CloudBackupPresentationCoordinator {
            .verification
        }

        coordinator.update(
            context: presentableContext(
                isNavigationSettled: false,
                presentationPolicy: .requiresUnlockedAuth
            )
        )

        XCTAssertNil(coordinator.currentPresentation)
        XCTAssertEqual(coordinator.queuedPresentation, CloudBackupRootPresentation.verificationPrompt)
    }

    @MainActor
    func testQueuedVerificationPromptPresentsAfterNavigationSettles() {
        let coordinator = CloudBackupPresentationCoordinator {
            .verification
        }

        coordinator.update(
            context: presentableContext(
                isNavigationSettled: false,
                presentationPolicy: .requiresUnlockedAuth
            )
        )
        coordinator.update(
            context: presentableContext(
                isNavigationSettled: true,
                presentationPolicy: .requiresUnlockedAuth
            )
        )

        XCTAssertEqual(coordinator.currentPresentation, CloudBackupRootPresentation.verificationPrompt)
        XCTAssertNil(coordinator.queuedPresentation)
    }

    @MainActor
    func testVisibleVerificationPromptIsNotDismissedByNavigationSettling() {
        let coordinator = CloudBackupPresentationCoordinator {
            .verification
        }

        coordinator.update(context: presentableContext(presentationPolicy: .requiresUnlockedAuth))
        XCTAssertEqual(coordinator.currentPresentation, CloudBackupRootPresentation.verificationPrompt)

        coordinator.update(
            context: presentableContext(
                isNavigationSettled: false,
                presentationPolicy: .requiresUnlockedAuth
            )
        )

        XCTAssertEqual(coordinator.currentPresentation, CloudBackupRootPresentation.verificationPrompt)
    }

    @MainActor
    func testVisibleVerificationPromptDismissesForAppAlertDuringNavigationSettling() {
        let coordinator = CloudBackupPresentationCoordinator {
            .verification
        }

        coordinator.update(context: presentableContext(presentationPolicy: .requiresUnlockedAuth))
        XCTAssertEqual(coordinator.currentPresentation, CloudBackupRootPresentation.verificationPrompt)

        coordinator.update(
            context: presentableContext(
                appHasAlert: true,
                isNavigationSettled: false,
                presentationPolicy: .requiresUnlockedAuth
            )
        )

        XCTAssertNil(coordinator.currentPresentation)
        XCTAssertEqual(coordinator.queuedPresentation, CloudBackupRootPresentation.verificationPrompt)
    }

    @MainActor
    func testLocalDetailBlockerKeepsRootPromptQueuedUntilPresenterIsReady() {
        let coordinator = CloudBackupPresentationCoordinator {
            .verification
        }

        coordinator.update(context: presentableContext(presentationPolicy: .requiresUnlockedAuth))
        coordinator.setBlocker(.cloudBackupDetailDialog, active: true)

        XCTAssertNil(coordinator.currentPresentation)
        XCTAssertEqual(coordinator.queuedPresentation, .verificationPrompt)
        guard let readinessRequestID = coordinator.presentationTransitions.readinessRequestID else {
            return XCTFail("Expected the root prompt dismissal to wait for presenter readiness")
        }

        coordinator.presenterDidBecomeReady(readinessRequestID)

        XCTAssertNil(coordinator.currentPresentation)
        XCTAssertEqual(coordinator.queuedPresentation, .verificationPrompt)

        coordinator.setBlocker(.cloudBackupDetailDialog, active: false)

        XCTAssertEqual(coordinator.currentPresentation, .verificationPrompt)
        XCTAssertNil(coordinator.queuedPresentation)
    }

    func testRootPromptCompletionShowsSuccessFloaterFeedback() {
        XCTAssertEqual(
            cloudBackupVerificationFeedback(for: .completed(source: .rootPrompt)),
            .successFloater("Cloud Backup Verified")
        )
    }

    func testMissingRestorePasskeySuggestsAnotherPasskey() {
        XCTAssertEqual(
            OnboardingRestoreFailure.failed(.passkeyNotFound).localizedMessage,
            "Cove couldn't find the requested passkey. Please try again or choose another passkey."
        )
    }

    func testRootPromptFailureShowsAlertFeedback() {
        XCTAssertEqual(
            cloudBackupVerificationFeedback(
                for: .failed(source: .rootPrompt, failure: .retry(reason: .quotaExceeded, detail: nil, retryAction: nil))
            ),
            .failureAlert(
                title: "Cloud Backup Verification Failed",
                message: "Your cloud storage is full. Free up space, then try again."
            )
        )
    }

    func testNonRootVerificationResultsDoNotShowGlobalFeedback() {
        let sources: [CloudBackupVerificationSource] = [
            .settings,
            .cloudBackupDetail,
            .onboarding,
        ]

        for source in sources {
            XCTAssertNil(
                cloudBackupVerificationFeedback(for: .completed(source: source)),
                "completed source \(source) should use its local UI"
            )
            XCTAssertNil(
                cloudBackupVerificationFeedback(
                    for: .failed(source: source, failure: .retry(reason: .quotaExceeded, detail: nil, retryAction: nil))
                ),
                "failed source \(source) should use its local UI"
            )
        }
    }

    private func presentableContext(
        appHasAlert: Bool = false,
        isNavigationSettled: Bool = true,
        presentationPolicy: CloudBackupPresentationPolicy
    ) -> CloudBackupPresentationContext {
        CloudBackupPresentationContext(
            scenePhase: .active,
            isUnlocked: true,
            isCoverPresented: false,
            appHasAlert: appHasAlert,
            appHasSheet: false,
            isViewingCloudBackup: false,
            isNavigationSettled: isNavigationSettled,
            presentationPolicy: presentationPolicy
        )
    }

    private func cloudBackupEnableContext() -> CloudBackupEnableContext {
        CloudBackupEnableContext(
            savedPasskeyConfirmation: .manual,
            verificationSource: .settings
        )
    }
}
