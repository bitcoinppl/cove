//
//  SettingsRow.swift
//  Cove
//
//  Created by Praveen Perera on 2/4/25.
//

import SwiftUI

struct SettingsRow: View {
    @Environment(AppManager.self) private var app

    let title: String
    var subtitle: String? = nil

    /// A short status beside the title, such as whether Tor is connected
    var badge: SettingsRowBadge? = nil

    /// The setting's current value, shown at the trailing edge as iOS Settings does
    var value: String? = nil
    var valueIdentifier: String? = nil

    var route: SettingsRoute? = nil

    var icon: SettingsIcon? = nil
    var symbol: String? = nil

    var onTapGesture: (() -> Void)? = nil

    @Environment(\.dynamicTypeSize) private var dynamicTypeSize

    var body: some View {
        HStack {
            // at accessibility sizes the icon left too little room for a title such as
            // "Appearance", which iOS split with a hyphen, so the title takes the icon's room
            if !dynamicTypeSize.isAccessibilitySize {
                icon ?? SettingsIcon(symbol: symbol ?? "")
            }

            SettingsRowTitle(title: title, subtitle: subtitle, badge: badge)

            Spacer()

            if let value {
                SettingsRowValue(value: value, identifier: valueIdentifier)
            }

            if route != nil {
                Image(systemName: "chevron.right")
                    .foregroundColor(Color(UIColor.tertiaryLabel))
                    .font(.footnote)
                    .fontWeight(.semibold)
            }
        }
        .padding(.vertical, 1)
        .contentShape(Rectangle())
        .onTapGesture {
            if let onTapGesture { return onTapGesture() }
            if let route { return app.pushRoute(Route.settings(route)) }
        }
    }
}

private struct SettingsRowValue: View {
    let value: String
    let identifier: String?

    var body: some View {
        Text(value)
            .font(.subheadline)
            .uiTestTruncationProbe()
            .foregroundStyle(.secondary)
            // an empty identifier is SwiftUI's default, so a row without one gets none
            .accessibilityIdentifier(identifier ?? "")
    }
}

/// A short status shown in a tinted capsule beside a row's title
struct SettingsRowBadge: Equatable {
    let text: String
    let color: Color
    var identifier: String? = nil
}

private struct SettingsRowTitle: View {
    let title: String
    let subtitle: String?
    let badge: SettingsRowBadge?

    var body: some View {
        VStack(alignment: .leading, spacing: 2) {
            HStack(spacing: 8) {
                Text(title)
                    .font(.subheadline)
                    .uiTestTruncationProbe()

                if let badge {
                    Text(badge.text)
                        .font(.caption2)
                        .fontWeight(.semibold)
                        .foregroundStyle(badge.color)
                        .uiTestTruncationProbe()
                        .padding(.horizontal, 7)
                        .padding(.vertical, 2)
                        .background(badge.color.opacity(0.16), in: Capsule())
                        .accessibilityIdentifier(badge.identifier ?? "")
                }
            }

            if let subtitle, !subtitle.isEmpty {
                Text(subtitle)
                    .font(.caption2)
                    .uiTestTruncationProbe()
                    .foregroundStyle(.secondary)
            }
        }
        .padding(8)
    }
}

#Preview {
    VStack {
        Form {
            SettingsRow(title: String(localized: "Currency"), icon: SettingsIcon(symbol: "dollarsign.circle"))
            SettingsRow(title: String(localized: "Currency"), route: .fiatCurrency, icon: SettingsIcon(symbol: "dollarsign.circle"))
            SettingsRow(title: String(localized: "Node"), route: .node, icon: SettingsIcon(symbol: "point.3.filled.connected.trianglepath.dotted"))
        }
    }
    .environment(AppManager.shared)
}
