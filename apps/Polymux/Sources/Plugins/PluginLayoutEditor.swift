import SwiftUI
import PolymuxKit

/// Arranges the switcher and the shared Scoped buttons. The call button stays fixed.
struct PluginLayoutEditor: View {
    let store: PluginStore
    let onBack: () -> Void
    @Environment(\.panelClose) private var close
    @State private var switcher: [String]
    @State private var buttons: [ButtonRow]
    @State private var previewTab = PluginTab.chats
    @State private var previewPanel: String?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private struct ButtonRow: Identifiable, Hashable {
        let id: String
        /// Shares glass with the row above.
        var merged: Bool
    }

    init(store: PluginStore, onBack: @escaping () -> Void) {
        self.store = store
        self.onBack = onBack
        let layout = store.list?.layout ?? PluginLayout()
        _switcher = State(initialValue: layout.switcher)
        _buttons = State(initialValue: layout.buttons.flatMap { group in
            group.enumerated().map { ButtonRow(id: $0.element, merged: $0.offset > 0) }
        })
    }

    private var hasGlobal: Bool { switcher.count > 1 }

    var body: some View {
        PanelView("Arrange", onClose: { close() }, onBack: onBack, width: PanelSize.width, height: PanelSize.maximumHeight,
                  closeLabel: "Close Settings") {
            Form {
                Section { preview.stageRow() }
                    .panelRow()
                if hasGlobal { switcherSection }
                if !buttons.isEmpty { buttonSection }
            }
            .formStyle(.grouped)
            #if os(iOS)
            .environment(\.editMode, .constant(.active))
            #endif
            .accessibilityIdentifier("plugin.layout")
        }
        .panelDismiss(onClose: { close() })
        .onChange(of: switcher) { _, _ in save() }
        .onChange(of: buttons) { _, _ in save() }
    }

    private var switcherSection: some View {
        Section {
            ForEach(switcher, id: \.self) { name in
                HStack {
                    Label(title(name), pluginSymbol: symbol(name)).labelStyle(PluginLabel()).lineLimit(1)
                    Spacer(minLength: 8)
                    arrows(title(name), first: name == switcher.first, last: name == switcher.last) { shift(name, by: $0) }
                }
            }
            .onMove { switcher.move(fromOffsets: $0, toOffset: $1) }
        } header: {
            Text("Switcher").foregroundStyle(.primary)
        }
        .panelRow()
    }

    private var buttonSection: some View {
        Section {
            ForEach($buttons) { $row in
                HStack {
                    Label(title(row.id), pluginSymbol: symbol(row.id)).labelStyle(PluginLabel()).lineLimit(1)
                    Spacer(minLength: 8)
                    if row.id != buttons.first?.id {
                        Text("Merge").foregroundStyle(.muted).accessibilityHidden(true)
                        Toggle("Merge", isOn: $row.merged)
                            .labelsHidden()
                            .toggleStyle(.switch)
                            .controlSize(.mini)
                            .accessibilityLabel("Merge \(title(row.id))")
                    }
                    arrows(title(row.id), first: row.id == buttons.first?.id, last: row.id == buttons.last?.id) { shift(row: row.id, by: $0) }
                }
            }
            .onMove { buttons.move(fromOffsets: $0, toOffset: $1) }
        } header: {
            Text("Buttons").foregroundStyle(.primary)
        }
        .panelRow()
    }

    /// A small window laid out like the app, with the real switcher and buttons where they sit, to try out.
    private var preview: some View {
        DemoStage(interactive: true) {
            PreviewWindow {
                if hasGlobal {
                    PluginSwitcher(tabs: switcherTabs, selection: $previewTab)
                }
            } header: {
                PluginButtons(groups: previewGroups, selected: previewPanel) { plugin in
                    previewPanel = previewPanel == plugin.name ? nil : plugin.name
                }
                PanelNavButton(symbol: "phone", label: "Speech conversation") {}
            }
        }
        .animation(Motion.move.unless(reduceMotion), value: switcher)
        .animation(Motion.move.unless(reduceMotion), value: groups)
    }

    private func arrows(_ name: String, first: Bool, last: Bool, move: @escaping (Int) -> Void) -> some View {
        HStack(spacing: 2) {
            Button("Move up", systemImage: "arrow.up") { move(-1) }
                .accessibilityLabel("Move \(name) up").help("Move up").disabled(first)
            Button("Move down", systemImage: "arrow.down") { move(1) }
                .accessibilityLabel("Move \(name) down").help("Move down").disabled(last)
        }
        .labelStyle(.iconOnly).buttonStyle(.borderless)
    }

    private func shift(_ name: String, by offset: Int) {
        guard let index = switcher.firstIndex(of: name), switcher.indices.contains(index + offset) else { return }
        switcher.swapAt(index, index + offset)
    }

    private func shift(row id: String, by offset: Int) {
        guard let index = buttons.firstIndex(where: { $0.id == id }), buttons.indices.contains(index + offset) else { return }
        buttons.swapAt(index, index + offset)
    }

    private var switcherTabs: [PluginTab] {
        switcher.map { PluginTab(id: $0, plugin: store.plugin(named: $0)) }
    }

    private var groups: [[String]] {
        var out: [[String]] = []
        for (index, row) in buttons.enumerated() {
            if row.merged, index > 0, !out.isEmpty { out[out.count - 1].append(row.id) } else { out.append([row.id]) }
        }
        return out
    }

    private var previewGroups: [[Plugin]] {
        groups.map { group in group.compactMap(store.plugin(named:)) }.filter { !$0.isEmpty }
    }

    private func title(_ name: String) -> String {
        name == PluginTab.chats ? "Chats" : store.plugin(named: name)?.title ?? name
    }

    private func symbol(_ name: String) -> String {
        PluginSwitcher.symbol(PluginTab(id: name, plugin: store.plugin(named: name)))
    }

    private func save() {
        store.save(layout: PluginLayout(switcher: switcher, buttons: groups))
    }
}

private extension View {
    /// A stage fills its row edge to edge, inside the card's own inset.
    func stageRow() -> some View {
        listRowInsets(EdgeInsets(top: 6, leading: 6, bottom: 6, trailing: 6))
    }
}

/// The app in miniature: a sidebar with chats over its footer, and a chat with its header controls.
private struct PreviewWindow<Footer: View, Header: View>: View {
    @ViewBuilder let footer: () -> Footer
    @ViewBuilder let header: () -> Header
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        HStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 12) {
                HStack(spacing: 6) {
                    ForEach(0..<3, id: \.self) { _ in Circle().fill(.primary.opacity(0.15)).frame(width: 9, height: 9) }
                }
                .padding(.leading, 6)
                ForEach([0.7, 0.5, 0.62], id: \.self) { width in chatRow(width) }
                Spacer(minLength: 0)
                footer().padding(.horizontal, -ComposerMetrics.edge + 6).padding(.bottom, -ComposerMetrics.edge + 6)
            }
            .padding(10)
            .frame(width: 210)
            .background(surface)
            Divider()
            VStack(spacing: 10) {
                HStack(spacing: 8) {
                    Spacer(minLength: 0)
                    header()
                }
                Spacer(minLength: 0)
                bubble(0.55, mine: false)
                bubble(0.4, mine: true)
                Capsule().fill(.primary.opacity(0.06)).frame(height: 30)
            }
            .padding(12)
            .frame(maxWidth: .infinity)
            .background(PanelSurface.color(scheme))
        }
        .frame(height: 250)
        .clipShape(.rect(cornerRadius: 14, style: .continuous))
        .overlay {
            RoundedRectangle(cornerRadius: 14, style: .continuous).strokeBorder(.primary.opacity(0.12), lineWidth: 0.5)
        }
        .shadow(color: .black.opacity(0.18), radius: 12, y: 6)
    }

    private var surface: Color {
        #if os(macOS)
        SidebarFade.surface(scheme)
        #else
        AppBackground.color(scheme)
        #endif
    }

    private func chatRow(_ width: CGFloat) -> some View {
        HStack(spacing: 8) {
            Circle().fill(.primary.opacity(0.12)).frame(width: 22, height: 22)
            GeometryReader { proxy in
                Capsule().fill(.primary.opacity(0.1)).frame(width: proxy.size.width * width, height: 7)
                    .frame(maxHeight: .infinity)
            }
            .frame(height: 22)
        }
    }

    private func bubble(_ width: CGFloat, mine: Bool) -> some View {
        GeometryReader { proxy in
            Capsule().fill(mine ? Color.accentColor.opacity(0.35) : .primary.opacity(0.08))
                .frame(width: proxy.size.width * width, height: 26)
                .frame(maxWidth: .infinity, alignment: mine ? .trailing : .leading)
        }
        .frame(height: 26)
    }
}
