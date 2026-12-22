import SwiftUI

protocol TaggedAlertPresentable {
    associatedtype AlertPresentationContext

    func alert(context: AlertPresentationContext) -> AnyAlertBuilder
}

protocol TaggedSheetPresentable {
    associatedtype SheetPresentationContext

    func sheet(context: SheetPresentationContext) -> AnyView
}

extension View {
    func presentingAlert<Item: TaggedAlertPresentable>(
        _ item: Binding<TaggedItem<Item>?>,
        context: Item.AlertPresentationContext,
        defaultTitle: LocalizedStringKey = "Alert"
    ) -> some View {
        alert(
            item.wrappedValue?.item.alert(context: context).title ?? defaultTitle,
            isPresented: isPresenting(item),
            presenting: item.wrappedValue,
            actions: { $0.item.alert(context: context).actions },
            message: { $0.item.alert(context: context).message }
        )
    }

    func presentingSheet<Item: TaggedSheetPresentable>(
        _ item: Binding<TaggedItem<Item>?>,
        context: Item.SheetPresentationContext
    ) -> some View {
        modifier(
            UnlockedSheetPresentation(sheet: item, style: .sheet) { taggedItem in
                taggedItem.item.sheet(context: context)
            }
        )
    }

    /// Presents a sheet and an alert from one view, holding the alert back while any presentation
    /// in the window is still sliding in or away
    ///
    /// UIKit can't present an alert from a view that is still dismissing a sheet, and SwiftUI then
    /// drops the alert for good. That happens when one update closes a sheet and raises the alert,
    /// such as a QR code that scans while the scanner sheet is still sliding up, or a Receive sheet
    /// that closes because its address failed to load and reports it through the app's alert. The
    /// sheet can be this view's own or one a screen below it presents, which this view can't see,
    /// so the alert waits until UIKit has no presentation in flight. An alert raised while a sheet
    /// stays open shows over it. A new alert or sheet also waits while the app is locked, since UIKit
    /// would present it over the PIN screen, and locking closes a sheet that is already open
    func presentingSheetAndAlert<SheetItem: TaggedSheetPresentable, AlertItem: TaggedAlertPresentable>(
        sheet: Binding<TaggedItem<SheetItem>?>,
        sheetContext: SheetItem.SheetPresentationContext,
        style: SheetPresentationStyle = .sheet,
        alert: Binding<TaggedItem<AlertItem>?>,
        alertContext: AlertItem.AlertPresentationContext,
        defaultTitle: LocalizedStringKey = "Alert"
    ) -> some View {
        modifier(
            SheetAndAlertPresentation(
                sheet: sheet,
                sheetContext: sheetContext,
                style: style,
                alert: alert,
                alertContext: alertContext,
                defaultTitle: defaultTitle
            )
        )
    }

    private func isPresenting(_ item: Binding<TaggedItem<some Any>?>) -> Binding<Bool> {
        Binding(
            get: { item.wrappedValue != nil },
            set: { isPresented in
                if !isPresented { item.wrappedValue = nil }
            }
        )
    }
}

/// How `presentingSheetAndAlert` shows its sheet
enum SheetPresentationStyle {
    case sheet
    case fullScreenCover
}

/// Presents a sheet only while the app is unlocked
///
/// The app lock is a SwiftUI overlay that UIKit presents a sheet above. A sheet asked for while the
/// app is locked waits for the unlock, and a mode switch drops it first. A sheet that is open when
/// the lock engages closes for good, as leaving the foreground closes it
private struct UnlockedSheetPresentation<Item, SheetContent: View>: ViewModifier {
    @Binding var sheet: TaggedItem<Item>?
    let style: SheetPresentationStyle
    let sheetContent: (TaggedItem<Item>) -> SheetContent

    /// The last sheet that reached the screen, which tells an open sheet from one still waiting
    @State private var openedSheetID: UUID?

    /// Read in `body`, so locking or unlocking updates the presentation
    private var isAppLocked: Bool {
        PresenterIdle.isAppLocked()
    }

    private var unlockedSheet: Binding<TaggedItem<Item>?> {
        Binding(
            get: { isAppLocked ? nil : sheet },
            set: { newSheet in
                // a sheet closed by the lock can report it late, when a newer one is already waiting
                if newSheet == nil, isAppLocked, sheet?.id != openedSheetID { return }

                sheet = newSheet
            }
        )
    }

    func body(content: Content) -> some View {
        presentingSheet(content)
            .onChange(of: isAppLocked) { _, isLocked in
                guard isLocked, let sheet, sheet.id == openedSheetID else { return }

                self.sheet = nil
            }
    }

    @ViewBuilder
    private func presentingSheet(_ content: Content) -> some View {
        switch style {
        case .sheet:
            content.sheet(item: unlockedSheet, content: openedSheet)
        case .fullScreenCover:
            content.fullScreenCover(item: unlockedSheet, content: openedSheet)
        }
    }

    private func openedSheet(_ taggedItem: TaggedItem<Item>) -> some View {
        sheetContent(taggedItem)
            .onAppear { openedSheetID = taggedItem.id }
    }
}

private struct SheetAndAlertPresentation<SheetItem: TaggedSheetPresentable, AlertItem: TaggedAlertPresentable>: ViewModifier {
    @Binding var sheet: TaggedItem<SheetItem>?
    let sheetContext: SheetItem.SheetPresentationContext
    let style: SheetPresentationStyle
    @Binding var alert: TaggedItem<AlertItem>?
    let alertContext: AlertItem.AlertPresentationContext
    let defaultTitle: LocalizedStringKey

    /// The alert cleared to show, once no presentation in the window was sliding in or away
    @State private var releasedAlertID: UUID?

    /// Read in `body`, so locking or unlocking restarts the release
    private var isAppLocked: Bool {
        PresenterIdle.isAppLocked()
    }

    private var alertShown: Binding<Bool> {
        Binding(
            get: { alert != nil && alert?.id == releasedAlertID },
            set: { isPresented in
                // only the alert on screen can be dismissed, not a newer one still held back
                if !isPresented, alert?.id == releasedAlertID { alert = nil }
            }
        )
    }

    func body(content: Content) -> some View {
        content.alert(
            alert?.item.alert(context: alertContext).title ?? defaultTitle,
            isPresented: alertShown,
            presenting: alert,
            actions: { $0.item.alert(context: alertContext).actions },
            message: { $0.item.alert(context: alertContext).message }
        )
        .modifier(UnlockedSheetPresentation(sheet: $sheet, style: style, sheetContent: sheetContent))
        .task(id: AlertRelease(alertID: alert?.id, isAppLocked: isAppLocked)) {
            await releaseAlertOncePresenterIsIdle()
        }
    }

    private func sheetContent(_ taggedItem: TaggedItem<SheetItem>) -> some View {
        taggedItem.item.sheet(context: sheetContext)
    }

    private func releaseAlertOncePresenterIsIdle() async {
        guard let alertID = alert?.id, alertID != releasedAlertID else { return }

        // the app lock is a SwiftUI overlay that UIKit presents an alert above, so an alert raised
        // behind it, such as a Cloud Backup failure, waits for the unlock, which restarts this task.
        // A decoy unlock resets the app first, which drops an alert the main wallets raised
        guard !isAppLocked else { return }

        // a dismissal the same update started can reach UIKit just after this task starts, and
        // the presenter counts as idle only on consecutive checks, so the wait still sees it.
        // A wait that times out starts again, since releasing the alert over a presentation still
        // in flight drops it. The lock can engage during the wait, before SwiftUI restarts this
        // task, so a locked wait ends at once and the unlock starts a new one
        while !Task.isCancelled, !isAppLocked {
            if case .ready = await PresenterIdle.waitUntilReady() { break }
        }

        guard !Task.isCancelled, !isAppLocked else { return }

        releasedAlertID = alertID
    }
}

/// What restarts an alert's release: a new alert, or the app locking or unlocking
private struct AlertRelease: Equatable {
    let alertID: UUID?
    let isAppLocked: Bool
}
