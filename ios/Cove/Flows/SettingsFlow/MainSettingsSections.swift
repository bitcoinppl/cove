//
//  MainSettingsSections.swift
//  Cove
//
//  Created by Praveen Perera on 6/30/26.
//

import SwiftUI

struct MainSettingsGeneralSection: View {
    @State private var tor = TorManager.shared

    var body: some View {
        Section(header: Text("General")) {
            SettingsRow(title: String(localized: "Network"), route: .network, symbol: "network")
            SettingsRow(title: String(localized: "Appearance"), route: .appearance, symbol: "sun.max.fill")
            SettingsRow(
                title: String(localized: "Node"),
                route: .node,
                symbol: "point.3.filled.connected.trianglepath.dotted"
            )
            // Tor is listed once it has been on; until then the node screen links to it
            if tor.showsInSettings {
                SettingsRow(
                    title: String(localized: "Tor"),
                    badge: tor.status.settingsBadge,
                    value: tor.mode?.settingsSummary,
                    valueIdentifier: "settings.tor.value",
                    route: .tor,
                    symbol: "network.badge.shield.half.filled"
                )
            }
            SettingsRow(
                title: String(localized: "Block Explorer"),
                route: .blockExplorer,
                symbol: "safari"
            )
            SettingsRow(title: String(localized: "Currency"), route: .fiatCurrency, symbol: "dollarsign.circle")
            SettingsRow(title: String(localized: "Payjoin"), route: .payjoin, symbol: "arrow.triangle.merge")
                // the row's title and icon are separate elements, so the test target is the whole row
                .accessibilityElement(children: .combine)
                .accessibilityAddTraits(.isButton)
                .accessibilityIdentifier("settings.payjoin")
        }
    }
}

struct MainSettingsAdvancedSection: View {
    var body: some View {
        Section(header: Text("Advanced")) {
            SettingsRow(
                title: String(localized: "PayJoin Relay"),
                route: .ohttpRelay,
                symbol: "arrow.triangle.2.circlepath"
            )
        }
    }
}

struct MainSettingsBackupSection: View {
    let isVisible: Bool
    let exportAll: () -> Void
    let importAll: () -> Void
    let verifyBackup: () -> Void

    var body: some View {
        if isVisible {
            Section(header: backupHeader) {
                SettingsRow(title: String(localized: "Export All"), symbol: "square.and.arrow.up") {
                    exportAll()
                }

                SettingsRow(title: String(localized: "Import All"), symbol: "square.and.arrow.down") {
                    importAll()
                }

                SettingsRow(title: String(localized: "Verify Backup"), symbol: "checkmark.shield") {
                    verifyBackup()
                }
            }
        }
    }

    private var backupHeader: some View {
        HStack(spacing: 6) {
            Text("Backup")

            Text("BETA")
                .font(.caption2)
                .fontWeight(.semibold)
                .foregroundStyle(.white)
                .padding(.horizontal, 6)
                .padding(.vertical, 2)
                .background(Color.statusWarning, in: Capsule())
        }
    }
}

struct MainSettingsBetaToggleSection: View {
    let isVisible: Bool
    let betaToggle: Binding<Bool>
    let betaImportExportToggle: Binding<Bool>

    var body: some View {
        if isVisible {
            Section {
                Toggle("Beta Features", isOn: betaToggle)
                Toggle("Enable Beta Import Export", isOn: betaImportExportToggle)
            } footer: {
                Text("Disable to hide experimental features")
            }
        }
    }
}
