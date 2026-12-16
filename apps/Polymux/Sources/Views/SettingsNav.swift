import SwiftUI

/// The settings modal's left column: search above the tabs, like System Settings.
struct SettingsNav: View {
    @Binding var category: SettingsTab
    @State private var query = ""
    @State private var chosen: String?
    @State private var hovered: String?
    @Namespace private var selection
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    /// Matches the macOS Settings sidebar width.
    static let width: CGFloat = 200
    /// A row's inset and the gap after its icon, shared by the search field so both columns line up.
    static let rowInset: CGFloat = 10
    static let iconGap: CGFloat = 9

    private var text: String { query.trimmingCharacters(in: .whitespaces) }
    private var results: [SettingsEntry] { SettingsEntry.all.filter { $0.matches(text) } }

    var body: some View {
        VStack(spacing: PanelStyle.rowInset) {
            search
            if text.isEmpty {
                VStack(spacing: 2) {
                    ForEach(SettingsTab.allCases) { tab in
                        row(SettingsEntry(tab: tab), selected: category == tab) { category = tab }
                    }
                }
                // The highlight slides to the chosen tab.
                .animation(Motion.move.unless(reduceMotion), value: category)
                Spacer(minLength: 0)
            } else if results.isEmpty {
                Text("No results.").foregroundStyle(.muted)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                ScrollView {
                    VStack(spacing: 2) {
                        ForEach(results) { entry in
                            row(entry, selected: chosen == entry.id) {
                                chosen = entry.id
                                category = entry.tab
                            }
                        }
                    }
                    .animation(Motion.move.unless(reduceMotion), value: chosen)
                }
                .scrollIndicators(.never)
            }
        }
        .padding(.horizontal, 10)
        // The search field lines up with the pane's header row.
        .padding(.top, 20)
        .padding(.bottom, 12)
        .frame(width: Self.width)
        .onChange(of: text.isEmpty) { _, empty in if empty { chosen = nil } }
    }

    private var search: some View {
        HStack(spacing: PanelStyle.rowInset) {
            PanelSearch("Search settings", text: $query, glyph: 22)
            if !query.isEmpty {
                Button { query = "" } label: { Image(systemName: "xmark.circle.fill") }
                    .buttonStyle(.plain).foregroundStyle(.muted)
                    .accessibilityLabel("Clear settings search").help("Clear search")
            }
        }
        .padding(.horizontal, Self.rowInset)
        .frame(height: 36)
        .glassEffect(.regular, in: Capsule())
    }

    /// A tab, or a found section with its tab beneath, as System Settings lists results.
    private func row(_ entry: SettingsEntry, selected: Bool, action: @escaping () -> Void) -> some View {
        Button(action: action) {
            HStack(spacing: Self.iconGap) {
                TabIcon(tab: entry.tab)
                VStack(alignment: .leading, spacing: 1) {
                    Text(entry.title).lineLimit(1)
                    if !entry.isTab {
                        Text(entry.tab.title).font(.subheadline).foregroundStyle(.muted).lineLimit(1)
                    }
                }
            }
            .font(.body)
            .frame(maxWidth: .infinity, minHeight: 32, alignment: .leading)
            .padding(.horizontal, Self.rowInset)
            .padding(.vertical, 3)
            .background {
                ZStack {
                    if selected {
                        RoundedRectangle(cornerRadius: PanelStyle.rowRadius)
                            .fill(.primary.opacity(PanelStyle.selectedTint))
                            .matchedGeometryEffect(id: "selection", in: selection)
                    } else if hovered == entry.id {
                        RoundedRectangle(cornerRadius: PanelStyle.rowRadius).fill(.primary.opacity(PanelStyle.hoverTint))
                    }
                }
            }
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .pointerHover { inside in
            if inside { hovered = entry.id } else if hovered == entry.id { hovered = nil }
        }
        .accessibilityLabel(entry.isTab ? entry.title : "\(entry.title), \(entry.tab.title)")
        .accessibilityAddTraits(selected ? [.isSelected] : [])
    }
}

/// iPhone's Settings home: search above a grouped list of tabs that push into their pane.
struct SettingsList: View {
    @Binding var category: SettingsTab
    let open: () -> Void
    @State private var query = ""

    private var text: String { query.trimmingCharacters(in: .whitespaces) }
    private var entries: [SettingsEntry] {
        text.isEmpty ? SettingsTab.allCases.map { SettingsEntry(tab: $0) } : SettingsEntry.all.filter { $0.matches(text) }
    }

    var body: some View {
        List {
            Section {
                PanelSearch("Search settings", text: $query)
                    .padding(.horizontal, PanelStyle.headingInset)
                    .frame(height: 40)
                    .glassEffect(.regular, in: Capsule())
                    .listRowBackground(Color.clear)
                    .listRowInsets(EdgeInsets())
            }
            Section {
                ForEach(entries) { entry in
                    Button {
                        category = entry.tab
                        open()
                    } label: {
                        HStack(spacing: 12) {
                            TabIcon(tab: entry.tab)
                            VStack(alignment: .leading, spacing: 1) {
                                Text(entry.title).lineLimit(1)
                                if !entry.isTab {
                                    Text(entry.tab.title).font(.subheadline).foregroundStyle(.muted).lineLimit(1)
                                }
                            }
                            Spacer(minLength: 8)
                            Image(systemName: "chevron.right").font(.footnote.weight(.semibold)).foregroundStyle(.muted)
                        }
                        .frame(minHeight: 48)
                        .contentShape(Rectangle())
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(entry.isTab ? entry.title : "\(entry.title), \(entry.tab.title)")
                    .listRowInsets(EdgeInsets(top: 0, leading: 16, bottom: 0, trailing: 16))
                    .panelRow()
                }
            }
            if entries.isEmpty {
                Text("No results.").foregroundStyle(.muted).frame(maxWidth: .infinity).listRowBackground(Color.clear)
            }
        }
        .settingsForm()
        .scrollContentBackground(.hidden)
    }
}

/// A tab's glyph on its coloured tile, like System Settings.
struct TabIcon: View {
    let tab: SettingsTab

    var body: some View {
        tab.icon.resizable().scaledToFit()
            .fontWeight(.medium)
            .frame(width: 14, height: 14)
            .foregroundStyle(.white)
            .frame(width: 22, height: 22)
            .background(tab.tint.gradient, in: .rect(cornerRadius: 6, style: .continuous))
            .accessibilityHidden(true)
    }
}

/// A pane section's glyph on a coloured tile, like System Settings' page rows.
struct SectionTile: View {
    let symbol: String
    var tint: Color = .gray

    var body: some View {
        Image(systemName: symbol)
            .resizable().scaledToFit()
            .fontWeight(.medium)
            .frame(width: 14, height: 14)
            .foregroundStyle(.white)
            .frame(width: 22, height: 22)
            .background(tint.gradient, in: .rect(cornerRadius: 6, style: .continuous))
            .accessibilityHidden(true)
    }
}

/// A pane section's title with its tile; the trailing view holds the section's button.
struct SectionHeader<Trailing: View>: View {
    let title: String
    let symbol: String
    let tint: Color
    var trailing: Trailing

    init(_ title: String, symbol: String, tint: Color = .gray, @ViewBuilder trailing: () -> Trailing) {
        self.title = title
        self.symbol = symbol
        self.tint = tint
        self.trailing = trailing()
    }

    init(_ title: String, symbol: String, tint: Color = .gray) where Trailing == EmptyView {
        self.init(title, symbol: symbol, tint: tint) { EmptyView() }
    }

    var body: some View {
        HStack(spacing: 8) {
            SectionTile(symbol: symbol, tint: tint)
            Text(title).foregroundStyle(Color.primary)
            Spacer(minLength: 8)
            trailing
        }
    }
}

/// A tab or one of its sections, found by its title or the rows inside it.
struct SettingsEntry: Identifiable {
    let tab: SettingsTab
    /// Nil for the tab itself.
    let section: String?
    let terms: [String]

    init(tab: SettingsTab, section: String? = nil, terms: [String] = []) {
        self.tab = tab
        self.section = section
        self.terms = terms
    }

    var isTab: Bool { section == nil }
    var title: String { section ?? tab.title }
    var id: String { section.map { "\(tab.rawValue).\($0)" } ?? tab.rawValue }

    func matches(_ query: String) -> Bool {
        ([title] + terms).contains { $0.localizedStandardContains(query) }
    }

    /// Every entry in tab order: the tab, then its sections.
    @MainActor static var all: [SettingsEntry] {
        SettingsTab.allCases.flatMap { [SettingsEntry(tab: $0, terms: terms($0))] + sections($0) }
    }

    /// Tabs without sections are found by what they hold.
    private static func terms(_ tab: SettingsTab) -> [String] {
        switch tab {
        case .vault: VaultCategory.allCases.filter { $0 != .all }.map(\.title) + ["Import"]
        case .plugins: ["Installed", "Marketplace", "Arrange"]
        default: []
        }
    }

    /// Each tab's section titles and row labels, as its pane shows them.
    @MainActor private static func sections(_ tab: SettingsTab) -> [SettingsEntry] {
        var list: [SettingsEntry] = []
        func add(_ title: String, _ terms: [String] = []) {
            list.append(SettingsEntry(tab: tab, section: title, terms: terms))
        }
        switch tab {
        case .general:
            add("Appearance", ["Theme", "Light", "Dark", "Switcher badges"])
            #if os(macOS)
            add("Startup", ["Launch at login"])
            #endif
            add("Notifications", ["Allow notifications"])
            #if os(macOS)
            add("Permissions", ["System permissions", "Manage permissions"] + Permissions.shared.all.map(\.title))
            add("Onboarding", ["Run Setup Again"])
            #endif
            add("Device Access", Connections.available.map(Connections.title))
        case .voice:
            add("Live voice", ["Provider", "Model", "Voice name", "Fallbacks", "Voice language"])
            add("Dictation", ["Dictation language", "Filler words", "Smart spacing", "Spoken symbols", "Spoken formatting", "Output fixes", "On-device polish"])
            add("Dictionary", ["Sounds like", "Add dictionary word"])
            add("Recognition", ["Engine", "Apple Speech", "Listening for", "Multilingual"])
        case .network:
            add("Networks", ["Join network"])
            if ServerHost.shared.available { add("This Mac", ["Run a server here"]) }
        case .models:
            add("Default model", ["Model", "Reasoning"])
            add("Providers")
            add("Generation", ["Image", "Video"])
        case .updates:
            #if os(macOS)
            add("Client", ["Version", "Check automatically", "Client channel", "Stable", "Dev"])
            #else
            add("Client", ["Version"])
            #endif
            add("Server", ["Version", "Server channel", "Updates", "Automatic", "Manual", "Stable", "Dev"])
        case .shortcuts:
            add("Shortcuts", AppShortcutAction.allCases.map(\.title))
        case .vault, .plugins: break
        }
        return list
    }
}
