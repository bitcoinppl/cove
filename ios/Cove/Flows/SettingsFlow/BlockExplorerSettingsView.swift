import MijickPopups
import SwiftUI

struct BlockExplorerSettingsView: View {
    private let config = Database().globalConfig()

    @State private var input: String
    @State private var preview: String
    @State private var selectedOption: BlockExplorerOption
    @State private var isSaving = false
    @State private var showInvalidUrlAlert = false
    @State private var showUpdateFailedAlert = false
    @FocusState private var isInputFocused: Bool

    init() {
        let config = Database().globalConfig()
        let input = config.customBlockExplorer(network: .bitcoin) ?? ""
        _input = State(initialValue: input)
        _preview = State(initialValue: config.effectiveBlockExplorerPreview(network: .bitcoin))
        _selectedOption = State(initialValue: config.selectedBlockExplorerOption(network: .bitcoin))
    }

    var body: some View {
        Form {
            BlockExplorerInformationSections(preview: preview)
            BlockExplorerOptionsSection(selectedOption: selectedOption, onSelect: select)

            if selectedOption == .custom {
                CustomBlockExplorerSection(
                    input: $input,
                    isInputFocused: $isInputFocused,
                    isSaveDisabled: isSaving
                        || input == (config.customBlockExplorer(network: .bitcoin) ?? ""),
                    onInputChanged: updatePreview,
                    onSave: save,
                    onReset: reset
                )
            }
        }
        .scrollContentBackground(.hidden)
        .navigationTitle("Block Explorer")
        .alert("Invalid URL", isPresented: $showInvalidUrlAlert) {
            Button("OK", role: .cancel) {}
        } message: {
            Text("Enter a valid URL, IP address, or block explorer template.")
        }
        .alert("Unable to Update Block Explorer", isPresented: $showUpdateFailedAlert) {
            Button("OK", role: .cancel) {}
        } message: {
            Text("Try again later.")
        }
    }

    private func select(_ option: BlockExplorerOption) {
        if selectedOption == option {
            return
        }

        switch option {
        case .custom:
            selectedOption = .custom
            input = ""
            updatePreview(for: input)
        default:
            savePreset(option)
        }
    }

    private func savePreset(_ option: BlockExplorerOption) {
        do {
            let normalized = try config.setBlockExplorerOption(
                network: .bitcoin,
                option: option
            )
            input = normalized ?? ""
            preview = config.effectiveBlockExplorerPreview(network: .bitcoin)
            selectedOption = config.selectedBlockExplorerOption(network: .bitcoin)
        } catch {
            showUpdateFailedAlert = true
        }
    }

    private func reload() {
        input = config.customBlockExplorer(network: .bitcoin) ?? ""
        preview = config.effectiveBlockExplorerPreview(network: .bitcoin)
        selectedOption = config.selectedBlockExplorerOption(network: .bitcoin)
    }

    private func updatePreview(for value: String) {
        do {
            preview = try config.previewCustomBlockExplorer(
                network: .bitcoin,
                input: value
            )
        } catch {
            Log.error("Unable to preview custom block explorer: \(error.localizedDescription)")
            preview = ""
        }
    }

    private func save() {
        guard !isSaving else { return }

        let inputToSave = input

        isSaving = true
        isInputFocused = false

        do {
            let normalized = try config.setCustomBlockExplorer(
                network: .bitcoin,
                input: inputToSave
            )
            input = normalized
            preview = config.effectiveBlockExplorerPreview(network: .bitcoin)
            selectedOption = config.selectedBlockExplorerOption(network: .bitcoin)

            Task { @MainActor in
                await dismissAllPopups()
                try? await Task.sleep(for: .milliseconds(250))
                await MiddlePopup(state: .success(String(localized: "Block explorer saved successfully")))
                    .dismissAfter(2)
                    .present()
            }
        } catch {
            Log.error("Unable to save custom block explorer: \(error.localizedDescription)")
            showInvalidUrlAlert = true
        }

        isSaving = false
    }

    private func reset() {
        do {
            try config.clearCustomBlockExplorer(network: .bitcoin)
            reload()
        } catch {
            Log.error("Unable to reset custom block explorer: \(error.localizedDescription)")
            showUpdateFailedAlert = true
        }
    }
}

private struct BlockExplorerInformationSections: View {
    let preview: String

    var body: some View {
        BlockExplorerDescriptionSection()
        BlockExplorerPreviewSection(preview: preview)
    }
}

private struct BlockExplorerDescriptionSection: View {
    var body: some View {
        Section {
            Text(
                "Block explorers are public websites for checking Bitcoin transaction details and confirmations. Cove opens the selected explorer when you view a transaction."
            )
            .font(.footnote)
            .foregroundStyle(.secondary)
        } header: {
            Text("Description")
        }
    }
}

private struct BlockExplorerPreviewSection: View {
    let preview: String

    var body: some View {
        Section("Preview") {
            Text(preview)
                .font(.footnote.monospaced())
                .textSelection(.enabled)
        }
    }
}

private struct BlockExplorerOptionsSection: View {
    let selectedOption: BlockExplorerOption
    let onSelect: (BlockExplorerOption) -> Void

    var body: some View {
        Section("Explorer") {
            ForEach(allBlockExplorerOptions(), id: \.self) { option in
                BlockExplorerOptionRow(
                    option: option,
                    isSelected: selectedOption == option,
                    onSelect: onSelect
                )
            }
        }
    }
}

private struct BlockExplorerOptionRow: View {
    let option: BlockExplorerOption
    let isSelected: Bool
    let onSelect: (BlockExplorerOption) -> Void

    var body: some View {
        HStack {
            Text(option.displayName())

            Spacer()

            if isSelected {
                Image(systemName: "checkmark")
                    .foregroundStyle(.blue)
                    .font(.footnote)
                    .fontWeight(.semibold)
            }
        }
        .contentShape(Rectangle())
        .onTapGesture(perform: select)
    }

    private func select() {
        onSelect(option)
    }
}

private struct CustomBlockExplorerSection: View {
    @Binding var input: String
    let isInputFocused: FocusState<Bool>.Binding
    let isSaveDisabled: Bool
    let onInputChanged: (String) -> Void
    let onSave: () -> Void
    let onReset: () -> Void

    var body: some View {
        Section("Custom") {
            TextField("URL or template", text: $input)
                .keyboardType(.URL)
                .textInputAutocapitalization(.never)
                .autocorrectionDisabled()
                .lineLimit(1)
                .submitLabel(.done)
                .focused(isInputFocused)
                .onChange(of: input, inputChanged)
                .onSubmit(onSave)

            Button("Save", action: onSave)
                .disabled(isSaveDisabled)

            Button("Reset to Default", role: .destructive, action: onReset)
        }
    }

    private func inputChanged(_: String, _ newValue: String) {
        onInputChanged(newValue)
    }
}

#Preview {
    BlockExplorerSettingsView()
        .environment(AppManager.shared)
}
