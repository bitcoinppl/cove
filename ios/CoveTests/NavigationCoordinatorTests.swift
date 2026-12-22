@testable import Cove
import CoveCore
import XCTest

@MainActor
final class NavigationCoordinatorTests: XCTestCase {
    func testAdvanceMarksNavigationUnsettledUntilCurrentGenerationSettles() async {
        let sleeper = NavigationTestSleeper()
        let tracker = TestGenerationTracker()
        let coordinator = NavigationCoordinator(
            routeClient: TestNavigationRouteClient(),
            navigationGenerations: tracker,
            sleep: sleeper.sleep
        )

        let generation = coordinator.advanceNavigationGeneration()

        XCTAssertFalse(coordinator.isNavigationSettled)
        XCTAssertTrue(coordinator.isNavigationGenerationCurrent(generation))

        await sleeper.waitForSleepCount(1)
        sleeper.resumeNext()
        await waitForNavigationSettled(coordinator)
    }

    func testOlderGenerationCannotSettleAfterNewGenerationAdvances() async {
        let sleeper = NavigationTestSleeper()
        let tracker = TestGenerationTracker()
        let coordinator = NavigationCoordinator(
            routeClient: TestNavigationRouteClient(),
            navigationGenerations: tracker,
            sleep: sleeper.sleep
        )

        let firstGeneration = coordinator.advanceNavigationGeneration()
        await sleeper.waitForSleepCount(1)

        let secondGeneration = coordinator.advanceNavigationGeneration()
        await sleeper.waitForSleepCount(2)

        XCTAssertFalse(coordinator.isNavigationGenerationCurrent(firstGeneration))
        XCTAssertTrue(coordinator.isNavigationGenerationCurrent(secondGeneration))

        sleeper.resumeNext()
        await Task.yield()
        XCTAssertFalse(coordinator.isNavigationSettled)

        sleeper.resumeNext()
        await waitForNavigationSettled(coordinator)
    }

    func testRapidSidebarNavigationOnlyRunsLatestAction() async {
        let sleeper = NavigationTestSleeper()
        let tracker = TestGenerationTracker()
        let coordinator = NavigationCoordinator(
            routeClient: TestNavigationRouteClient(),
            navigationGenerations: tracker,
            sleep: sleeper.sleep
        )
        var isSidebarVisible = true
        var actions: [String] = []

        coordinator.closeSidebarThenNavigate(isSidebarVisible: &isSidebarVisible) {
            actions.append("first")
        }

        XCTAssertFalse(isSidebarVisible)
        await sleeper.waitForSleepCount(2)

        isSidebarVisible = true
        coordinator.closeSidebarThenNavigate(isSidebarVisible: &isSidebarVisible) {
            actions.append("second")
        }

        XCTAssertFalse(isSidebarVisible)
        await sleeper.waitForSleepCount(4)

        sleeper.resumeFirstSleep(duration: .milliseconds(250))
        await Task.yield()
        XCTAssertTrue(actions.isEmpty)

        sleeper.resumeFirstSleep(duration: .milliseconds(250))
        await waitForActions(["second"], currentActions: { actions })
        XCTAssertEqual(actions, ["second"])

        sleeper.resumeAll()
    }

    /// Back and the swipe back count as navigation even when the user ends up on the same screen, but
    /// leave the generation alone, which would cancel the wallet load of the screen they return to
    func testAPathTheStackWroteCountsWithoutEndingALoad() {
        let coordinator = NavigationCoordinator(
            routeClient: TestNavigationRouteClient(),
            navigationGenerations: TestGenerationTracker()
        )
        // reading AppManager.shared before startup ends stops the test host, and only the path matters here
        var router = Router(app: FfiApp(noHandle: .init()), default: .settings(.main), routes: [])
        let path: [Route] = [.settings(.main), .settings(.network)]
        coordinator.applyStackPath(path, router: &router)

        let load = coordinator.captureLoadAndResetGeneration()
        let mark = coordinator.markNavigation()
        coordinator.applyStackPath(path, router: &router)
        XCTAssertFalse(coordinator.hasNavigated(since: mark), "the same path goes nowhere")

        coordinator.applyStackPath([.settings(.main)], router: &router)
        XCTAssertEqual(router.routes, [.settings(.main)])
        XCTAssertTrue(coordinator.hasNavigated(since: mark), "going back should count")

        coordinator.applyStackPath(path, router: &router)
        XCTAssertEqual(router.routes, path)
        XCTAssertTrue(coordinator.hasNavigated(since: mark), "returning to the screen should not undo the count")
        XCTAssertTrue(coordinator.isNavigationGenerationCurrent(load), "going back ended a load")

        let later = coordinator.markNavigation()
        coordinator.advanceNavigationGeneration()
        XCTAssertTrue(coordinator.hasNavigated(since: later), "navigation the app starts should count")
    }

    private func waitForNavigationSettled(
        _ coordinator: NavigationCoordinator,
        file: StaticString = #filePath,
        line: UInt = #line
    ) async {
        for _ in 0 ..< 50 {
            if coordinator.isNavigationSettled { break }
            await Task.yield()
        }

        XCTAssertTrue(coordinator.isNavigationSettled, file: file, line: line)
    }

    private func waitForActions(
        _ expectedActions: [String],
        currentActions: @MainActor () -> [String],
        file: StaticString = #filePath,
        line: UInt = #line
    ) async {
        for _ in 0 ..< 50 {
            if currentActions() == expectedActions { break }
            await Task.yield()
        }

        XCTAssertEqual(currentActions(), expectedActions, file: file, line: line)
    }
}

private final class TestGenerationTracker: GenerationTrackerProtocol, @unchecked Sendable {
    private var current: UInt64 = 0

    func advance() -> GenerationToken {
        current += 1
        return GenerationToken(value: current)
    }

    func capture() -> GenerationToken {
        GenerationToken(value: current)
    }

    func isCurrent(capturedToken: GenerationToken) -> Bool {
        capturedToken.value == current
    }
}

@MainActor
private final class NavigationTestSleeper {
    private struct PendingSleep {
        let duration: Duration
        let continuation: CheckedContinuation<Void, Error>
    }

    private var continuations: [PendingSleep] = []
    private(set) var sleepDurations: [Duration] = []

    func sleep(_ duration: Duration) async throws {
        sleepDurations.append(duration)
        try await withCheckedThrowingContinuation { continuation in
            continuations.append(PendingSleep(duration: duration, continuation: continuation))
        }
    }

    func resumeNext() {
        let pending = continuations.removeFirst()
        pending.continuation.resume(returning: ())
    }

    func resumeFirstSleep(duration: Duration) {
        guard let index = continuations.firstIndex(where: { $0.duration == duration }) else {
            XCTFail("expected pending sleep for \(duration)")
            return
        }

        let pending = continuations.remove(at: index)
        pending.continuation.resume(returning: ())
    }

    func resumeAll() {
        while !continuations.isEmpty {
            resumeNext()
        }
    }

    func waitForSleepCount(
        _ count: Int,
        file: StaticString = #filePath,
        line: UInt = #line
    ) async {
        for _ in 0 ..< 50 {
            if sleepDurations.count >= count { break }
            await Task.yield()
        }

        XCTAssertEqual(sleepDurations.count, count, file: file, line: line)
    }
}

private final class TestNavigationRouteClient: NavigationRouteClient {
    func dispatch(action _: AppAction) throws {}

    func loadAndResetDefaultRoute(route _: Route) {}

    func resetAfterLoading(to _: [Route]) {}

    func resetDefaultRouteTo(route _: Route) {}

    func resetNestedRoutesTo(defaultRoute _: Route, nestedRoutes _: [Route]) {}
}
