import SwiftUI

/// The option the Mode picker shows, which runs ahead of the saved mode while the user fills in
/// a proxy they haven't saved yet
enum TorModeChoice: CaseIterable, Hashable {
    case off
    case builtIn
    case proxy

    init(_ mode: TorMode) {
        self = switch mode {
        case .off: .off
        case .builtIn: .builtIn
        case .proxy: .proxy
        }
    }

    var title: String {
        switch self {
        case .off: "Off"
        case .builtIn: "Built-in Tor"
        case .proxy: "Tor proxy"
        }
    }

    var footer: String {
        switch self {
        case .off:
            "Cove connects to your node and to price and fee servers directly."
        case .builtIn:
            "The first start takes a few seconds while Tor joins the network."
        case .proxy:
            "Use a Tor app you already run, like Orbot."
        }
    }

    /// Most people never run their own Tor, so this option waits under Advanced
    var isAdvanced: Bool {
        self == .proxy
    }

    var accessibilityIdentifier: String {
        switch self {
        case .off: "tor.mode.off"
        case .builtIn: "tor.mode.builtIn"
        case .proxy: "tor.mode.proxy"
        }
    }
}

extension TorMode {
    /// The short name the Settings row shows next to "Tor"
    var settingsSummary: String {
        switch self {
        case .off: "Off"
        case .builtIn: "Built-in"
        case .proxy: "Proxy"
        }
    }
}

/// How the picked option stands against the saved mode, which decides what Status can say
enum TorChoiceState: Equatable {
    /// The picked option is the saved mode, so Status describes it
    case saved

    /// The picked option went to Rust, which is still applying it
    case switching

    /// Tor proxy is picked but the address in its form isn't the one saved, so the saved mode
    /// stays in use
    case proxyNotSaved

    init(choice: TorModeChoice?, saved: TorMode?, proxyDraft: String) {
        self = switch choice {
        // a saved proxy describes its own address, not one the user is still typing
        case .some(.proxy) where saved?.proxyAddress != proxyDraft: .proxyNotSaved
        case saved.map(TorModeChoice.init): .saved
        default: .switching
        }
    }
}

extension TorStatus {
    /// Whether traffic has a working route, which is what a Check Connection result describes
    var carriesTraffic: Bool {
        switch self {
        case .ready, .usingProxy: true
        case .off, .starting, .failed: false
        }
    }
}

extension TorMode? {
    /// What stays in use while a picked proxy isn't saved
    var proxyNotSavedNote: String {
        switch self {
        case .some(.off): "Tor stays off until you tap Use Proxy."
        case .some(.builtIn): "Cove keeps using Built-in Tor until you tap Use Proxy."
        case .some(.proxy): "Cove keeps using your saved proxy until you tap Use Proxy."
        case nil: "Nothing changes until you tap Use Proxy."
        }
    }
}

/// Where the Check Connection button stands, reset whenever the saved mode changes or its route
/// drops, since a result only describes the route it was checked on
enum TorConnectionCheckState: Equatable {
    case idle
    case checking
    case finished(Result<TorConnectionCheck, TorManagerError>)

    var isChecking: Bool {
        self == .checking
    }
}

struct TorSettingsScreen: View {
    @State private var tor = TorManager.shared

    @State private var choice: TorModeChoice?
    @State private var proxyInput: String
    @State private var proxyError: String?
    @State private var check = TorConnectionCheckState.idle
    @State private var checkTask: Task<Void, Never>?
    @FocusState private var isProxyFocused: Bool

    private let opensAdvanced: Bool

    /// Opens with the advanced options showing when `opensAdvanced`, for a link that offers a proxy
    init(opensAdvanced: Bool = false) {
        self.opensAdvanced = opensAdvanced
        let tor = TorManager.shared
        _choice = State(initialValue: tor.mode.map(TorModeChoice.init))
        _proxyInput = State(initialValue: tor.mode?.proxyAddress ?? tor.defaultProxyAddress())
    }

    private var choiceState: TorChoiceState {
        TorChoiceState(choice: choice, saved: tor.mode, proxyDraft: proxyInput)
    }

    /// Checking needs a Tor route, which only a saved mode other than Off has, and a result
    /// while a pick is still being applied would describe the old mode
    private var isCheckAvailable: Bool {
        choiceState == .saved && (tor.mode.map { $0 != .off } ?? false)
    }

    var body: some View {
        Form {
            TorModeSection(choice: choice, opensAdvanced: opensAdvanced, onSelect: select)
            TorProxySection(
                isVisible: choice == .proxy,
                notSavedNote: choiceState == .proxyNotSaved ? tor.mode.proxyNotSavedNote : nil,
                input: $proxyInput,
                error: proxyError,
                isFocused: $isProxyFocused,
                onInputChanged: clearProxyError,
                onUse: useProxy
            )

            // an unsaved proxy changes nothing yet, and the saved mode's status under the
            // proxy's checkmark would read as the proxy's
            if choiceState != .proxyNotSaved {
                TorStatusSection(
                    status: tor.status,
                    isSwitching: choiceState == .switching,
                    isCheckAvailable: isCheckAvailable,
                    check: check,
                    onRestart: restart,
                    onCheck: checkConnection
                )
            }
            TorAboutSection()
        }
        .scrollContentBackground(.hidden)
        .navigationTitle("Tor")
        .onChange(of: tor.mode, modeChanged)
        .onChange(of: tor.modeRejection, modeRejectionChanged)
        .onChange(of: tor.status.carriesTraffic, routeChanged)
        .onDisappear(perform: disappear)
        .modifier(TorModeRejectionAlert(rejection: tor.modeRejection, onDismiss: tor.dismissModeRejection))
    }

    private func select(_ next: TorModeChoice) {
        guard next != choice else { return }

        choice = next
        proxyError = nil

        // a check result describes the mode it ran under, which this pick replaces
        resetCheck()

        // every pick goes to Rust, which skips one matching the mode it last applied; a check
        // against the saved mode here would drop a quick reversal while a change is still saving
        switch next {
        case .off:
            tor.dispatch(action: .selectMode(.off))
        case .builtIn:
            tor.dispatch(action: .selectMode(.builtIn))
        // a proxy saves only once the user confirms its address with Use Proxy
        case .proxy:
            break
        }
    }

    private func useProxy() {
        switch tor.validateProxyAddress(proxyInput) {
        case let .success(address):
            proxyInput = address
            proxyError = nil
            isProxyFocused = false
            tor.dispatch(action: .selectMode(.proxy(address: address)))
        case let .failure(error):
            proxyError = error.description
        }
    }

    private func clearProxyError() {
        proxyError = nil
    }

    private func restart() {
        tor.dispatch(action: .restart)
    }

    private func checkConnection() {
        checkTask?.cancel()
        check = .checking

        checkTask = Task {
            let result = await tor.checkConnection()

            // the mode changed while the check ran, so its answer is about a route that's gone
            guard !Task.isCancelled else { return }

            check = .finished(result)
            checkTask = nil
        }
    }

    private func resetCheck() {
        checkTask?.cancel()
        checkTask = nil
        check = .idle
    }

    private func modeChanged(_: TorMode?, _ mode: TorMode?) {
        resetCheck()

        // an open proxy form holds the user's unsaved address, so a mode saved for an earlier
        // pick leaves it open
        if choice == .proxy { return }

        choice = mode.map(TorModeChoice.init)
    }

    /// A restart, like the one after iOS closes built-in Tor's proxy, keeps the saved mode but
    /// replaces the route an earlier check went through
    private func routeChanged(_: Bool, _ carriesTraffic: Bool) {
        guard !carriesTraffic else { return }

        resetCheck()
    }

    /// A refused change leaves the saved mode as it was, so the picker goes back to it
    private func modeRejectionChanged(_: TaggedItem<TorManagerError>?, _ rejection: TaggedItem<TorManagerError>?) {
        guard rejection != nil else { return }

        choice = tor.mode.map(TorModeChoice.init)
    }

    private func disappear() {
        resetCheck()

        // a refusal that arrives after the user left would otherwise pop up on the next visit
        tor.dismissModeRejection()
    }
}

private struct TorModeRejectionAlert: ViewModifier {
    let rejection: TaggedItem<TorManagerError>?
    let onDismiss: () -> Void

    private var isPresented: Binding<Bool> {
        Binding(
            get: { rejection != nil },
            set: { if !$0 { onDismiss() } }
        )
    }

    func body(content: Content) -> some View {
        content
            .alert("Couldn't Change Tor", isPresented: isPresented, presenting: rejection) { _ in
                Button("OK", role: .cancel, action: onDismiss)
            } message: { rejection in
                Text(rejection.item.description)
            }
    }
}

private struct TorModeSection: View {
    let choice: TorModeChoice?
    let opensAdvanced: Bool
    let onSelect: (TorModeChoice) -> Void

    var body: some View {
        Section {
            ForEach(TorModeChoice.allCases.filter { !$0.isAdvanced }, id: \.self) { option in
                TorModeRow(option: option, isSelected: option == choice, onSelect: onSelect)
            }

            TorAdvancedModes(choice: choice, isOpen: opensAdvanced, onSelect: onSelect)
        } header: {
            Text("Mode")
        } footer: {
            if let choice {
                Text(choice.footer)
            }
        }
    }
}

/// The Advanced row and, once it's open, the options under it
private struct TorAdvancedModes: View {
    let choice: TorModeChoice?
    let onSelect: (TorModeChoice) -> Void

    @State private var isOpen: Bool

    init(choice: TorModeChoice?, isOpen: Bool, onSelect: @escaping (TorModeChoice) -> Void) {
        self.choice = choice
        self.onSelect = onSelect
        _isOpen = State(initialValue: isOpen)
    }

    /// A picked advanced option keeps Advanced open, so its checkmark never hides
    private var isPicked: Bool {
        choice?.isAdvanced ?? false
    }

    var body: some View {
        TorAdvancedRow(isOpen: isOpen || isPicked, canClose: !isPicked) {
            withAnimation { isOpen.toggle() }
        }

        if isOpen || isPicked {
            ForEach(TorModeChoice.allCases.filter(\.isAdvanced), id: \.self) { option in
                TorModeRow(option: option, isSelected: option == choice, onSelect: onSelect)
            }
        }
    }
}

private struct TorAdvancedRow: View {
    let isOpen: Bool
    let canClose: Bool
    let onToggle: () -> Void

    var body: some View {
        Button(action: toggle) {
            HStack {
                Text("Advanced")
                    .foregroundStyle(.secondary)

                Spacer()

                if canClose {
                    Image(systemName: "chevron.right")
                        .rotationEffect(.degrees(isOpen ? 90 : 0))
                        .foregroundStyle(.tertiary)
                        .font(.footnote)
                        .fontWeight(.semibold)
                }
            }
            .contentShape(Rectangle())
        }
        .accessibilityValue(isOpen ? "Expanded" : "Collapsed")
        .accessibilityIdentifier("tor.mode.advanced")
    }

    private func toggle() {
        guard canClose else { return }

        onToggle()
    }
}

private struct TorModeRow: View {
    let option: TorModeChoice
    let isSelected: Bool
    let onSelect: (TorModeChoice) -> Void

    var body: some View {
        Button(action: select) {
            HStack {
                Text(option.title)
                    .foregroundStyle(.primary)

                Spacer()

                if isSelected {
                    Image(systemName: "checkmark")
                        .foregroundStyle(.blue)
                        .font(.footnote)
                        .fontWeight(.semibold)
                }
            }
            .contentShape(Rectangle())
        }
        .accessibilityAddTraits(isSelected ? .isSelected : [])
        .accessibilityIdentifier(option.accessibilityIdentifier)
    }

    private func select() {
        onSelect(option)
    }
}

private struct TorProxySection: View {
    let isVisible: Bool
    let notSavedNote: String?
    @Binding var input: String
    let error: String?
    let isFocused: FocusState<Bool>.Binding
    let onInputChanged: () -> Void
    let onUse: () -> Void

    var body: some View {
        if isVisible {
            Section {
                TorProxyAddressField(
                    input: $input,
                    error: error,
                    isFocused: isFocused,
                    onInputChanged: onInputChanged,
                    onSubmit: onUse
                )

                Button("Use Proxy", action: onUse)
                    .accessibilityIdentifier("tor.proxy.use")
            } header: {
                Text("Proxy")
            } footer: {
                if let notSavedNote {
                    Text(notSavedNote)
                        .accessibilityIdentifier("tor.proxy.notSaved")
                }
            }
        }
    }
}

private struct TorProxyAddressField: View {
    @Binding var input: String
    let error: String?
    let isFocused: FocusState<Bool>.Binding
    let onInputChanged: () -> Void
    let onSubmit: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            LabeledContent("Proxy address") {
                TextField("Proxy address", text: $input)
                    // host:port is digits, dots and a colon, which this keyboard shows first
                    .keyboardType(.numbersAndPunctuation)
                    .textInputAutocapitalization(.never)
                    .autocorrectionDisabled()
                    .multilineTextAlignment(.trailing)
                    .lineLimit(1)
                    .submitLabel(.done)
                    .focused(isFocused)
                    .onChange(of: input, inputChanged)
                    .onSubmit(onSubmit)
                    .accessibilityIdentifier("tor.proxy.address")
            }

            if let error {
                Text(error)
                    .font(.footnote)
                    .foregroundStyle(Color.statusError)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("tor.proxy.error")
            }
        }
    }

    private func inputChanged(_: String, _: String) {
        onInputChanged()
    }
}

private struct TorStatusSection: View {
    let status: TorStatus
    let isSwitching: Bool
    let isCheckAvailable: Bool
    let check: TorConnectionCheckState
    let onRestart: () -> Void
    let onCheck: () -> Void

    var body: some View {
        Section {
            TorStatusRow(presentation: isSwitching ? .switching : TorStatusPresentation(status), onRestart: onRestart)
            TorConnectionCheckRows(isVisible: isCheckAvailable, check: check, onCheck: onCheck)
        }
    }
}

/// What the Status row says for each `TorStatus`
private struct TorStatusPresentation {
    let title: String
    let message: String?
    let isConnecting: Bool
    let canRetry: Bool

    init(_ status: TorStatus) {
        switch status {
        case .off:
            self.init(title: "Off")
        case let .starting(percent):
            self.init(title: "Connecting… \(percent)%", isConnecting: true)
        case .ready:
            self.init(title: "Connected")
        case let .failed(message):
            self.init(title: "Not connected", message: message, canRetry: true)
        case .usingProxy:
            self.init(title: "Using proxy")
        }
    }

    /// A pick Rust is still applying, while the status still describes the old mode
    static let switching = TorStatusPresentation(title: "Switching…", isConnecting: true)

    private init(title: String, message: String? = nil, isConnecting: Bool = false, canRetry: Bool = false) {
        self.title = title
        self.message = message
        self.isConnecting = isConnecting
        self.canRetry = canRetry
    }
}

private struct TorStatusRow: View {
    let presentation: TorStatusPresentation
    let onRestart: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack {
                Text("Status")

                Spacer()

                if presentation.isConnecting {
                    ProgressView()
                        .controlSize(.small)
                }

                Text(presentation.title)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("tor.status")
            }

            if let message = presentation.message {
                Text(message)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
                    .accessibilityIdentifier("tor.status.message")
            }
        }

        if presentation.canRetry {
            Button("Try Again", action: onRestart)
                .accessibilityIdentifier("tor.restart")
        }
    }
}

private struct TorConnectionCheckRows: View {
    let isVisible: Bool
    let check: TorConnectionCheckState
    let onCheck: () -> Void

    var body: some View {
        if isVisible {
            Button(action: onCheck) {
                HStack {
                    Text("Check Connection")

                    Spacer()

                    if check.isChecking {
                        ProgressView()
                            .controlSize(.small)
                    }
                }
                .contentShape(Rectangle())
            }
            .disabled(check.isChecking)
            .accessibilityIdentifier("tor.checkConnection")

            TorConnectionCheckResult(check: check)
        }
    }
}

private struct TorConnectionCheckResult: View {
    private let text: String?
    private let color: Color

    init(check: TorConnectionCheckState) {
        switch check {
        case .idle, .checking:
            text = nil
            color = .secondary
        case let .finished(.success(result)) where result.isTor:
            text = "Traffic is going through Tor"
            color = .statusSuccess
        case .finished(.success):
            text = "This proxy isn't sending traffic through Tor"
            color = .statusWarning
        case let .finished(.failure(error)):
            text = error.description
            color = .statusError
        }
    }

    var body: some View {
        if let text {
            Text(text)
                .font(.footnote)
                .foregroundStyle(color)
                .fixedSize(horizontal: false, vertical: true)
                .accessibilityIdentifier("tor.checkConnection.result")
        }
    }
}

private struct TorAboutSection: View {
    var body: some View {
        Section("About") {
            Text(
                "Tor hides your IP address from the servers Cove talks to, like your node and price services.\n\nWhen Tor is on, Cove never connects without it. The only traffic that doesn't go through it is iCloud backups and passkeys, which iOS handles, and links you open in Safari."
            )
            .font(.footnote)
            .foregroundStyle(.secondary)
        }
    }
}

#Preview {
    NavigationStack {
        TorSettingsScreen()
    }
    .environment(AppManager.shared)
}
