//
//  SendFlowPresenter.swift
//  Cove
//
//  Created by Praveen Perera on 11/20/24.
//

import SwiftUI

@MainActor
protocol SendFlowRouting: AnyObject {
    func popRoute()
    func loadAndReset(to route: Route)
}

extension AppManager: SendFlowRouting {}

@Observable class SendFlowPresenter {
    typealias FocusField = SetAmountFocusField

    @ObservationIgnored
    private let routing: SendFlowRouting

    @ObservationIgnored
    let manager: WalletManager

    private var disappearing: Bool = false
    @ObservationIgnored
    private var disappearingResetWorkItem: DispatchWorkItem?
    var isDisappearing: Bool {
        disappearing
    }

    /// The kind of send being entered, which decides the fields its amount screen has
    ///
    /// `ManagerCache` sets it with the send flow manager it serves, since the confirm screen
    /// brings its own presenter and the amount screen uses that one after Back
    @ObservationIgnored
    var sessionKind: SendSessionKind = .normal {
        // the new kind may not have the field focused under the old one
        didSet { focusField = focusedField }
    }

    private var focusedField: FocusField?

    /// The amount screen's field with the keyboard, or none while the keyboard is closed
    ///
    /// Rust, the alerts and the keyboard toolbar all ask for the amount field when the amount
    /// isn't valid yet, as it isn't until the first fee loads. Coin control has no such field,
    /// the chosen coins set its amount, so there the request closes the keyboard. Holding on to
    /// it would leave the address with the keyboard and no toolbar to close it from
    var focusField: FocusField? {
        get { focusedField }
        set { focusedField = hasField(newValue) ? newValue : nil }
    }

    var sheetState: TaggedItem<SheetState>? = .none
    var alertState: TaggedItem<SendFlowAlertState>? = .none

    var lastWorkingFeeRate: Float?
    var erroredFeeRate: Float?

    init(app: AppManager, manager: WalletManager) {
        self.routing = app
        self.manager = manager
    }

    init(routing: SendFlowRouting, manager: WalletManager) {
        self.routing = routing
        self.manager = manager
    }

    private func hasField(_ field: FocusField?) -> Bool {
        switch (sessionKind, field) {
        case (.coinControl, .amount): false
        case (.normal, _), (.coinControl, .address), (.coinControl, .none): true
        }
    }

    @MainActor
    func popRoute() {
        routing.popRoute()
    }

    @MainActor
    func loadAndReset(to route: Route) {
        routing.loadAndReset(to: route)
    }

    enum SheetState: Equatable {
        case qr
        case fee
        case transferDestination
    }

    var alertStateBinding: Binding<TaggedItem<SendFlowAlertState>?> {
        Binding(
            get: {
                if self.disappearing { return nil }
                return self.alertState
            },
            set: { newValue in
                if newValue == nil {
                    self.clearAlert()
                } else {
                    self.alertState = newValue
                }
            }
        )
    }

    var sheetStateBinding: Binding<TaggedItem<SheetState>?> {
        Binding(
            get: { self.sheetState },
            set: { newValue in
                self.sheetState = newValue
            }
        )
    }

    func setDisappearing() {
        disappearingResetWorkItem?.cancel()
        self.disappearing = true

        let workItem = DispatchWorkItem { [weak self] in
            self?.disappearing = false
        }
        disappearingResetWorkItem = workItem
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.5, execute: workItem)
    }

    func clearAlert() {
        if alertState != nil {
            setDisappearing()
        }

        alertState = .none
    }
}
