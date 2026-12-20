//
//  NodeSelectionView.swift
//  Cove
//
//  Created by Praveen Perera on 7/18/24.
//

import MijickPopups
import SwiftUI

/// A node whose certificate Cove couldn't verify, waiting for the user to compare its fingerprint
private struct UntrustedCertificate {
    let node: Node
    let fingerprint: CertificateFingerprint
}

/// The selection remains locked until the check and any trust decision are complete
private enum NodeCheck {
    case idle
    case declined(Node)
    case checking(message: String?)
    case checkingInBackground
    case awaitingTrust(UntrustedCertificate)

    var certificate: UntrustedCertificate? {
        guard case let .awaitingTrust(certificate) = self else { return nil }
        return certificate
    }
}

/// How saving a custom node treats its certificate
private enum CustomNodeSaveAction {
    /// Keeps the certificate already trusted for the url, or asks when the node can't be verified
    case check
    /// Pins the certificate the user compared with their server's
    case trust(CertificateFingerprint)
}

struct NodeSelectionView: View {
    @Environment(AppManager.self) private var app

    /// private
    private let nodeSelector = NodeSelector()
    @State private var tor = TorManager.shared

    @State private var selectedRow: NodeRowSelection
    @State private var presetNodes: [Node]

    @State private var customNodeName: String = ""
    @State private var customUrl: String = ""

    @State private var showParseUrlAlert = false
    @State private var parseUrlMessage = ""

    @State private var check = NodeCheck.idle

    @State private var discovery = NodeDiscoveryManager()

    /// Set while the Tor screen is open on top, so leaving for it doesn't save the form
    @State private var isShowingTor = false

    init() {
        let savedNode = nodeSelector.selectedNode()
        selectedRow = NodeRowSelection(savedNode)
        presetNodes = nodeSelector.presetNodes()

        // a saved custom node opens in the form for its api
        if case let .custom(node) = savedNode {
            _customUrl = State(initialValue: node.url)
            _customNodeName = State(initialValue: node.name)
        }
    }

    /// The api the custom form saves as, which only a custom row decides
    var customNodeApiType: ApiType? {
        guard case let .custom(apiType) = selectedRow else { return nil }
        return apiType
    }

    var showCustomUrlField: Bool {
        customNodeApiType != nil
    }

    /// Whether the saved node is on the local network, which connects directly even with Tor on
    private var selectedNodeConnectsDirectly: Bool {
        !nodeSelector.connectsThroughTor(node: nodeSelector.selectedNode().toNode())
    }

    /// The saved custom node's url, which a server found on the network is saved as once picked
    private var selectedCustomUrl: String? {
        guard case let .custom(node) = nodeSelector.selectedNode() else { return nil }
        return node.url
    }

    /// What saving the custom form does, which turns on Tor first for a .onion URL while Tor is off
    ///
    /// Asked again each time the body runs, which a Tor mode change triggers since the body shows it
    private var customNodeSave: CustomNodeSave {
        guard let apiType = customNodeApiType, !customUrl.isEmpty else { return .save }
        return nodeSelector.customNodeSave(url: customUrl, apiType: apiType)
    }

    /// Whether the custom form holds something other than the saved custom node
    private var customFormHasUnsavedChanges: Bool {
        guard let apiType = customNodeApiType else { return false }
        guard case let .custom(savedNode) = nodeSelector.selectedNode() else { return true }

        return savedNode.apiType != apiType || savedNode.url != customUrl || savedNode.name != customNodeName
    }

    private var isCheckingSelection: Bool {
        switch check {
        case .idle, .declined: false
        case .checking, .checkingInBackground, .awaitingTrust: true
        }
    }

    /// Opens a Tor screen over this one, keeping the form as it is for the trip back
    private func openTor(_ route: SettingsRoute) {
        isShowingTor = true
        app.pushRoute(.settings(route))
    }

    @MainActor
    private func refreshNodeState() {
        let refreshedNodeSelector = NodeSelector()
        presetNodes = refreshedNodeSelector.presetNodes()
        selectedRow = NodeRowSelection(refreshedNodeSelector.selectedNode())
    }

    private func completeLoading(_ state: PopupState) {
        check = .idle

        Task { @MainActor in
            let dismissAfter: Double = switch state {
            case .failure:
                7
            case .success:
                2
            default: 0
            }

            await MiddlePopup(state: state)
                .dismissAfter(dismissAfter)
                .present()
        }
    }

    func checkAndSaveNode() {
        guard let apiType = customNodeApiType else { return }
        var node: Node? = nil

        do {
            node = try nodeSelector.parseCustomNode(url: customUrl, apiType: apiType, enteredName: customNodeName)
            customUrl = node?.url ?? customUrl
            customNodeName = node?.name ?? customNodeName
        } catch {
            showParseUrlAlert = true
            Log.error("Unable to parse custom node URL")
            switch error {
            case NodeSelectorError.ParseNodeUrlError:
                parseUrlMessage = String(localized: "Enter a valid node URL.")
            default:
                parseUrlMessage = String(localized: "Unable to check this node URL. Please try again.")
            }
        }

        if let node {
            saveCustomNode(node, turnsOnTor: customNodeSave == .turnOnTor, action: .check)
        }
    }

    /// Checks and saves a custom node, offering to trust a certificate Cove can't verify
    private func saveCustomNode(_ node: Node, turnsOnTor: Bool, action: CustomNodeSaveAction) {
        check = .checking(message: turnsOnTor ? "Turning on Tor to reach this node…" : nil)
        Task {
            do {
                switch action {
                case .check:
                    try await nodeSelector.checkAndSaveNode(node: node)
                case let .trust(fingerprint):
                    try await nodeSelector.trustCertificateAndSaveNode(node: node, fingerprint: fingerprint)
                }

                refreshNodeState()
                completeLoading(.success(customNodeSavedMessage(node, turnedOnTor: turnsOnTor)))
            } catch let NodeSelectorError.CertificateNotTrusted(fingerprint) {
                check = .awaitingTrust(UntrustedCertificate(node: node, fingerprint: fingerprint))
            } catch NodeSelectorError.SelectionSuperseded {
                check = .idle
            } catch NodeSelectorError.CertificateChanged {
                completeLoading(.failure(String(localized: "This server presented a different certificate than the one you trusted. It may have been reissued, or something may be intercepting the connection. Cove won't connect until the server presents the certificate you trusted.")))
            } catch NodeSelectorError.ReadCertificateError {
                completeLoading(.failure(String(localized: "Couldn't read the server's certificate.")))
            } catch {
                // the underlying error can include credentials from the URL
                Log.error("Failed to connect to custom node")
                completeLoading(.failure(String(localized: "Failed to connect to node. Please check the URL and try again.")))
            }
        }
    }

    /// The user compared the fingerprint with their server's and chose to trust it
    private func trustCertificate(_ untrusted: UntrustedCertificate) {
        let node = untrusted.node
        let turnsOnTor = nodeSelector.customNodeSave(url: node.url, apiType: node.apiType) == .turnOnTor
        saveCustomNode(node, turnsOnTor: turnsOnTor, action: .trust(untrusted.fingerprint))
    }

    private var showUntrustedCertificate: Binding<Bool> {
        Binding(
            get: { check.certificate != nil },
            set: { isPresented in
                // dismissal after Trust must not clear the new check
                if !isPresented, let certificate = check.certificate { check = .declined(certificate.node) }
            }
        )
    }

    /// A found server already proved it serves this network, and picking it runs the same check
    /// and save as a custom node
    private func selectDiscoveredNode(_ found: DiscoveredNode) {
        check = .checking(message: nil)
        Task {
            do {
                try await nodeSelector.checkAndSaveNode(node: found.node)

                // a picked server is saved as a custom node, which the custom form shows
                customUrl = found.node.url
                customNodeName = found.node.name
                refreshNodeState()
                completeLoading(.success(customNodeSavedMessage(found.node, turnedOnTor: false)))
            } catch NodeSelectorError.SelectionSuperseded {
                check = .idle
            } catch {
                completeLoading(.failure(String(localized: "Failed to connect to node. Please check the URL and try again.")))
            }
        }
    }

    private func customNodeSavedMessage(_ node: Node, turnedOnTor: Bool) -> String {
        if turnedOnTor { return "Tor is on and connected to your node" }
        return nodeSelector.connectsThroughTor(node: node) ? "Connected to your node through Tor" : "Connected to node successfully"
    }

    var body: some View {
        NodeSelectionForm(
            presetNodes: presetNodes,
            selectedRow: $selectedRow,
            lanSection: NodeSelectionLanSection(
                search: discovery.state,
                selectedUrl: selectedCustomUrl,
                onSearch: discovery.start,
                onStop: discovery.stop,
                onSelect: selectDiscoveredNode
            ),
            customUrl: $customUrl,
            customNodeName: $customNodeName,
            customNodeSave: customNodeSave,
            saveCustomNode: checkAndSaveNode,
            torMode: tor.mode,
            nodeConnectsDirectly: selectedNodeConnectsDirectly,
            openTor: openTor
        )
        // one selection is checked at a time, so an older check can't save over a newer choice
        .disabled(isCheckingSelection)
        .overlay { NodeCheckOverlay(check: $check) }
        .scrollContentBackground(.hidden)
        .onChange(of: selectedRow) { _, newSelectedRow in
            nodeSelectionChanged(to: newSelectedRow)
        }
        .onAppear { isShowingTor = false }
        .onDisappear(perform: saveCustomFormOnLeaving)
        .alert(isPresented: $showParseUrlAlert) {
            Alert(
                title: Text("Unable to parse URL"),
                message: Text(parseUrlMessage),
                dismissButton: .default(Text("OK")) {
                    showParseUrlAlert = false
                    parseUrlMessage = ""
                }
            )
        }
        .alert(
            "Unrecognized Certificate",
            isPresented: showUntrustedCertificate,
            presenting: check.certificate
        ) { untrusted in
            Button("Trust Certificate") { trustCertificate(untrusted) }
            Button("Cancel", role: .cancel) { check = .declined(untrusted.node) }
        } message: { untrusted in
            Text("Cove can't verify the certificate of \(untrusted.node.url). Only trust it if this SHA-256 fingerprint matches the one your server reports.\n\n\(untrusted.fingerprint)")
        }
    }

    /// Saves what was typed into the custom form when the screen goes away
    private func saveCustomFormOnLeaving() {
        // the Tor screen opens on top and comes back here, so the form isn't left yet; saving
        // a .onion URL now would turn on built-in Tor while the user is picking a proxy
        if isShowingTor { return }

        // one selection is checked at a time: older form values must not replace a preset or a
        // found server whose check is still running
        guard !isCheckingSelection else { return }

        // an explicit Save can retry a declined address, but leaving must not reconnect to it
        if case let .declined(node) = check, node.apiType == customNodeApiType, node.url == customUrl { return }

        // turning on Tor takes a tap on Connect through Tor, so leaving keeps the draft unsaved
        // and Tor off, as on Android
        guard customNodeSave != .turnOnTor else { return }

        // an unchanged saved node is not re-checked
        if customFormHasUnsavedChanges { checkAndSaveNode() }
    }

    private func nodeSelectionChanged(to newSelectedRow: NodeRowSelection) {
        let presetName: String
        switch newSelectedRow {
        // runs even for the saved node's row, whose fields may have been cleared by the other row
        case let .custom(apiType):
            restoreCustomNodeFields(for: apiType)
            return
        case let .preset(name):
            presetName = name
        }

        guard NodeRowSelection(nodeSelector.selectedNode()) != newSelectedRow else { return }
        guard let node = try? nodeSelector.selectPresetNode(name: presetName) else { return }

        check = .checking(message: nil)
        Task {
            do {
                try await nodeSelector.checkSelectedNode(node: node)
                refreshNodeState()
                // a clearnet node leaves Tor on, so the confirmation says how Cove reached it
                let route = nodeSelector.connectsThroughTor(node: node) ? " through Tor" : ""
                completeLoading(.success("Connected to \(node.url)\(route)"))
            } catch {
                completeLoading(.failure("Failed to connect to \(node.url), reason: \(error.localizedDescription)"))
            }
        }
    }

    private func restoreCustomNodeFields(for apiType: ApiType) {
        guard case let .custom(savedSelectedNode) = nodeSelector.selectedNode() else { return }

        if savedSelectedNode.apiType == apiType {
            customUrl = savedSelectedNode.url
            customNodeName = savedSelectedNode.name
            return
        }

        // the form saves on leaving, so the saved node's own values must not be re-saved under the
        // other api, while anything typed in is kept
        if customUrl == savedSelectedNode.url, customNodeName == savedSelectedNode.name {
            customUrl = ""
            customNodeName = ""
        }
    }
}

private struct NodeSelectionForm: View {
    let presetNodes: [Node]
    @Binding var selectedRow: NodeRowSelection
    let lanSection: NodeSelectionLanSection
    @Binding var customUrl: String
    @Binding var customNodeName: String
    let customNodeSave: CustomNodeSave
    let saveCustomNode: () -> Void
    let torMode: TorMode?
    let nodeConnectsDirectly: Bool
    let openTor: (SettingsRoute) -> Void

    var body: some View {
        Form {
            NodeSelectionPresetSection(
                presetNodes: presetNodes,
                selectedRow: $selectedRow
            )
            lanSection
            NodeSelectionCustomFields(
                customRow: CustomNodeRow(selectedRow),
                customUrl: $customUrl,
                customNodeName: $customNodeName,
                customNodeSave: customNodeSave,
                save: saveCustomNode,
                openProxy: { openTor(.torProxy) }
            )
            NodeSelectionTorSection(
                mode: torMode,
                nodeConnectsDirectly: nodeConnectsDirectly,
                openTor: { openTor(.tor) }
            )
        }
    }
}

/// How Cove's connections leave the device: a quiet link to Tor while it's off, and the Tor mode
/// while it's on, saying when the node itself connects directly
private struct NodeSelectionTorSection: View {
    let mode: TorMode?
    let nodeConnectsDirectly: Bool
    let openTor: () -> Void

    private var footer: String {
        nodeConnectsDirectly
            ? "Your node is on your local network, so Cove connects to it directly. Fee estimates and prices go through Tor."
            : "Your node, fee estimates and prices go through Tor."
    }

    var body: some View {
        if mode == .off {
            Section {} footer: {
                Button("Hide your IP with Tor", action: openTor)
                    .font(.footnote)
                    .accessibilityIdentifier("node.tor.link")
            }
        } else {
            Section {
                SettingsRow(
                    title: String(localized: "Tor"),
                    value: mode?.settingsSummary,
                    valueIdentifier: "node.tor.value",
                    route: .tor,
                    symbol: "network.badge.shield.half.filled",
                    onTapGesture: openTor
                )
            } footer: {
                Text(footer)
                    .accessibilityIdentifier("node.tor.footer")
            }
        }
    }
}

private struct NodeSelectionPresetSection: View {
    let presetNodes: [Node]
    @Binding var selectedRow: NodeRowSelection

    var body: some View {
        Section {
            ForEach(presetNodes, id: \.name) { node in
                NodeSelectionRow(
                    name: node.name,
                    isSelected: selectedRow == .preset(node.name),
                    select: { selectedRow = .preset(node.name) }
                )
            }
            ForEach(CustomNodeRow.allCases, id: \.self) { row in
                NodeSelectionRow(
                    name: row.rawValue,
                    isSelected: selectedRow == .custom(row.apiType),
                    select: { selectedRow = .custom(row.apiType) }
                )
            }
        }
    }
}

private struct NodeSelectionLanSection: View {
    let search: NodeDiscoveryState
    let selectedUrl: String?
    let onSearch: () -> Void
    let onStop: () -> Void
    let onSelect: (DiscoveredNode) -> Void

    private var isSearching: Bool {
        if case .searching = search { true } else { false }
    }

    /// Whether the search ended having found nothing, the only time Local Network access is in doubt
    private var foundNothing: Bool {
        if case let .finished(found) = search { found.isEmpty } else { false }
    }

    private var message: String? {
        switch search {
        case .idle, .stopped: nil
        case .searching: "Searching this network…"
        // an empty search shows LanSearchEmptyState instead
        case .finished: nil
        case .failed(.NoLocalNetwork): "Connect to Wi-Fi to find nodes on your network"
        case .failed(.LocalNetworkBlocked):
            "A VPN is blocking this network. Allow local network access in your VPN, or turn it off, to search."
        }
    }

    private var buttonTitle: String {
        switch search {
        case .idle: "Find Nodes on This Network"
        // a running search can be stopped, keeping the servers it found
        case .searching: "Stop"
        case .stopped, .finished, .failed: "Search Again"
        }
    }

    var body: some View {
        Section {
            if foundNothing {
                LanSearchEmptyState(searchAgain: onSearch)
            } else {
                ForEach(search.foundServers, id: \.node.url) { found in
                    DiscoveredNodeRow(
                        found: found,
                        isSelected: found.node.url == selectedUrl,
                        select: { onSelect(found) }
                    )
                }

                if let message {
                    LanSearchStatusRow(message: message, isSearching: isSearching)
                }

                Button(buttonTitle, action: isSearching ? onStop : onSearch)
                    .font(.subheadline)
            }
        } header: {
            Text("On This Network")
        }
    }
}

private struct LanSearchStatusRow: View {
    let message: String
    let isSearching: Bool

    var body: some View {
        HStack(spacing: 10) {
            if isSearching { ProgressView() }
            Text(message)
                .font(.subheadline)
                .foregroundStyle(.secondary)
        }
    }
}

/// Shown when a search finds nothing
///
/// iOS doesn't say whether Local Network access was granted, and can refuse the first search's
/// connections while it asks, so this covers both cases. A denied prompt never comes back, so
/// only Settings can undo it
private struct LanSearchEmptyState: View {
    let searchAgain: () -> Void

    var body: some View {
        VStack(spacing: 6) {
            Image(systemName: "antenna.radiowaves.left.and.right.slash")
                .font(.title2)
                .foregroundStyle(.secondary)
                .padding(.bottom, 4)
                .accessibilityHidden(true)

            Text("No Electrum servers found")
                .font(.headline)

            Text("Make sure Local Network is on for Cove, then search again.")
                .font(.footnote)
                .foregroundStyle(.secondary)
                .multilineTextAlignment(.center)

            // non-default styles keep each button's tap to itself inside a list row
            HStack(spacing: 10) {
                Button("Search Again", action: searchAgain)
                    .buttonStyle(.borderedProminent)

                Button("Open Settings", action: openSettings)
                    .buttonStyle(.bordered)
            }
            .font(.subheadline.weight(.semibold))
            .buttonBorderShape(.capsule)
            .padding(.top, 10)
        }
        .frame(maxWidth: .infinity)
        .padding(.vertical, 14)
    }

    private func openSettings() {
        guard let url = URL(string: UIApplication.openSettingsURLString) else { return }
        UIApplication.shared.open(url)
    }
}

private struct DiscoveredNodeRow: View {
    let found: DiscoveredNode
    let isSelected: Bool
    let select: () -> Void

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: 2) {
                Text(found.host)
                    .font(.subheadline)
                Text(found.software.map { "\($0) · \(found.address)" } ?? found.address)
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Spacer()

            if isSelected {
                // the selected trait says this to VoiceOver
                Image(systemName: "checkmark")
                    .foregroundStyle(.blue)
                    .font(.footnote)
                    .fontWeight(.semibold)
                    .accessibilityHidden(true)
            }
        }
        .contentShape(Rectangle())
        .onTapGesture(perform: select)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(isSelected ? [.isButton, .isSelected] : .isButton)
    }
}

/// The row selected on the node screen
///
/// Kept apart from the saved node's name, which the person chooses, so a custom node named like a
/// preset or like a custom row still selects its own row and re-saves with its own api
private enum NodeRowSelection: Hashable {
    case preset(String)
    case custom(ApiType)

    /// A saved custom node selects the custom row for its api, which shows it in the form
    init(_ selection: NodeSelection) {
        switch selection {
        case let .preset(node): self = .preset(node.name)
        case let .custom(node): self = .custom(node.apiType)
        }
    }
}

/// The rows that open the custom node form, each saving the node with its own api
private enum CustomNodeRow: String, CaseIterable {
    case electrum = "Custom Electrum"
    case esplora = "Custom Esplora"

    init?(_ selection: NodeRowSelection) {
        switch selection {
        case .preset: return nil
        case .custom(.electrum): self = .electrum
        case .custom(.esplora): self = .esplora
        }
    }

    var apiType: ApiType {
        switch self {
        case .electrum: .electrum
        case .esplora: .esplora
        }
    }
}

private struct NodeSelectionRow: View {
    let name: String
    let isSelected: Bool
    let select: () -> Void

    var body: some View {
        HStack {
            Text(name)
                .font(.subheadline)

            Spacer()

            if isSelected {
                // the selected trait says this to VoiceOver
                Image(systemName: "checkmark")
                    .foregroundStyle(.blue)
                    .font(.footnote)
                    .fontWeight(.semibold)
                    .accessibilityHidden(true)
            }
        }
        .contentShape(Rectangle())
        .onTapGesture(perform: select)
        .accessibilityElement(children: .combine)
        .accessibilityAddTraits(isSelected ? [.isButton, .isSelected] : .isButton)
    }
}

private struct NodeSelectionCustomFields: View {
    let customRow: CustomNodeRow?
    @Binding var customUrl: String
    @Binding var customNodeName: String
    let customNodeSave: CustomNodeSave
    let save: () -> Void
    let openProxy: () -> Void

    var body: some View {
        if let customRow {
            Section {
                NodeSelectionTextField(
                    title: "URL",
                    placeholder: "Enter URL",
                    text: $customUrl,
                    isUrl: true
                )
                NodeSelectionTextField(
                    title: "Name",
                    placeholder: "Node Name (optional)",
                    text: $customNodeName,
                    isUrl: false
                )
                Button(saveTitle, action: save)
                    .disabled(customUrl.isEmpty)
            } header: {
                Text(customRow.rawValue)
            } footer: {
                if customNodeSave == .turnOnTor {
                    VStack(alignment: .leading, spacing: 6) {
                        Text("This is a .onion address, so Cove will turn on built-in Tor to connect to it.")
                        Button("Use Orbot or another proxy instead", action: openProxy)
                            .font(.footnote)
                            .accessibilityIdentifier("node.tor.proxyLink")
                    }
                }
            }
        }
    }

    private var saveTitle: String {
        switch customNodeSave {
        case .save: "Save Custom Node"
        case .turnOnTor: "Connect through Tor"
        }
    }
}

private struct NodeSelectionTextField: View {
    let title: String
    let placeholder: String
    @Binding var text: String
    let isUrl: Bool

    var body: some View {
        HStack {
            Text(title)
                .frame(width: 60, alignment: .leading)

            TextField(placeholder, text: $text)
                .keyboardType(isUrl ? .URL : .default)
                .textInputAutocapitalization(.never)
        }
        .font(.subheadline)
    }
}

#Preview {
    SettingsContainer(route: .node)
        .environment(AppManager.shared)
        .environment(AuthManager.shared)
}

/// An immediate refusal can finish before a separately presented loading popup appears
private struct NodeCheckOverlay: View {
    @Binding var check: NodeCheck

    var body: some View {
        if case let .checking(message) = check {
            ZStack {
                Color.black.opacity(0.5).ignoresSafeArea()
                    .onTapGesture { check = .checkingInBackground }
                MiddlePopupView(state: .loading, message: message)
                    .padding(30)
                    .gesture(DragGesture().onEnded { value in
                        if max(abs(value.translation.width), abs(value.translation.height)) > 40 {
                            check = .checkingInBackground
                        }
                    })
            }
        }
    }
}
