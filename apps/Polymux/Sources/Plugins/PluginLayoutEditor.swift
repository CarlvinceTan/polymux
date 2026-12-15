import SwiftUI
import PolymuxKit

/// Arranges the switcher and the shared Scoped buttons. The call button stays fixed.
struct PluginLayoutEditor: View {
    let store: PluginStore
    let onBack: () -> Void
    @Environment(\.panelClose) private var close
    @State private var previewTab = PluginTab.chats
    @State private var previewPanel: String?
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private struct ButtonRow: Identifiable, Hashable {
        let id: String
        /// Shares glass with the row above.
        var merged: Bool
    }

    // The store already applies edits optimistically and reconciles them on refresh.
    private var switcher: [String] {
        get { store.layoutTabs.map(\.id) }
        nonmutating set { store.save(layout: PluginLayout(switcher: newValue, buttons: groups)) }
    }

    private var groups: [[String]] { store.list?.layout.buttons ?? [] }

    private var buttons: [ButtonRow] {
        get {
            groups.flatMap { group in
                group.enumerated().map { ButtonRow(id: $0.element, merged: $0.offset > 0) }
            }
        }
        nonmutating set {
            var groups: [[String]] = []
            for row in newValue {
                if row.merged, !groups.isEmpty { groups[groups.count - 1].append(row.id) }
                else { groups.append([row.id]) }
            }
            store.save(layout: PluginLayout(switcher: switcher, buttons: groups))
        }
    }

    var body: some View {
        PanelView("Arrange", onClose: { close() }, onBack: onBack, width: PanelSize.width, height: PanelSize.maximumHeight,
                  closeLabel: "Close Settings") {
            Form {
                if switcher.count > 1 { switcherSection }
                if !buttons.isEmpty { buttonSection }
            }
            .formStyle(.grouped)
            #if os(iOS)
            .environment(\.editMode, .constant(.active))
            #endif
            .accessibilityIdentifier("plugin.layout")
        }
        .panelDismiss(onClose: { close() })
        .onChange(of: store.installed) { _, _ in
            if !switcher.contains(previewTab) { previewTab = PluginTab.chats }
            if store.plugin(named: previewPanel) == nil { previewPanel = nil }
        }
    }

    private var switcherSection: some View {
        Section {
            switcherPreview
                .stageRow()
                .moveDisabled(true)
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
            buttonsPreview
                .stageRow()
                .moveDisabled(true)
            ForEach(buttons) { row in
                HStack {
                    Label(title(row.id), pluginSymbol: symbol(row.id)).labelStyle(PluginLabel()).lineLimit(1)
                    Spacer(minLength: 8)
                    if row.id != buttons.first?.id {
                        Text("Merge").foregroundStyle(.muted).accessibilityHidden(true)
                        Toggle("Merge", isOn: Binding(get: { row.merged }, set: { merged in
                            if let index = buttons.firstIndex(where: { $0.id == row.id }) { buttons[index].merged = merged }
                        }))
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

    /// The switcher where it sits: the foot of the sidebar, in the window's bottom-left corner.
    private var switcherPreview: some View {
        DemoStage(interactive: true, inset: false) {
            PluginSwitcher(tabs: store.layoutTabs, selection: $previewTab)
                .frame(width: WindowCrop.sidebar)
                .background(alignment: .bottomLeading) { WindowCrop(corner: .bottomLeading) }
                .frame(height: WindowCrop.stage - WindowCrop.margin, alignment: .bottom)
                .frame(height: WindowCrop.stage, alignment: .top)
        }
        .animation(Motion.move.unless(reduceMotion), value: switcher)
    }

    /// The buttons where they sit: the chat header, in the window's top-right corner.
    private var buttonsPreview: some View {
        DemoStage(interactive: true, inset: false) {
            HStack(spacing: 8) {
                PluginButtons(groups: previewGroups, selected: previewPanel) { plugin in
                    previewPanel = previewPanel == plugin.name ? nil : plugin.name
                }
                PanelNavButton(symbol: "phone", label: "Speech conversation") {}
            }
            .padding(12)
            .background(alignment: .topTrailing) { WindowCrop(corner: .topTrailing) }
            .frame(height: WindowCrop.stage - WindowCrop.margin, alignment: .top)
            .frame(height: WindowCrop.stage, alignment: .bottom)
        }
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

    private var previewGroups: [[Plugin]] {
        groups.map { group in group.compactMap(store.plugin(named:)) }.filter { !$0.isEmpty }
    }

    private func title(_ name: String) -> String {
        name == PluginTab.chats ? "Chats" : store.plugin(named: name)?.title ?? name
    }

    private func symbol(_ name: String) -> String {
        PluginSwitcher.symbol(PluginTab(id: name, plugin: store.plugin(named: name)))
    }
}

private extension View {
    /// A stage fills its row edge to edge, inside the card's own inset.
    func stageRow() -> some View {
        listRowInsets(EdgeInsets(top: 6, leading: 6, bottom: 6, trailing: 6))
    }
}

/// A corner of the app's window, larger than the stage so its other edges run out of view.
private struct WindowCrop: View {
    enum Corner { case bottomLeading, topTrailing }
    let corner: Corner
    @Environment(\.colorScheme) private var scheme

    static let sidebar: CGFloat = 250
    /// The stage's height, and the gap between the window's corner and the stage's edge.
    static let stage: CGFloat = 132
    static let margin: CGFloat = 22
    private let radius: CGFloat = 16

    var body: some View {
        HStack(spacing: 0) {
            sidebarSide
                .frame(width: Self.sidebar)
                .background(sidebarSurface)
            Divider()
            chatSide
                .frame(width: 520)
                .background(PanelSurface.color(scheme))
        }
        .frame(height: 320)
        .clipShape(shape)
        .overlay { shape.strokeBorder(.primary.opacity(0.12), lineWidth: 0.5) }
        .shadow(color: .black.opacity(0.16), radius: 12, y: 4)
        // Only the corner shows: the window extends past the stage away from it.
        .frame(width: corner == .bottomLeading ? Self.sidebar : nil, alignment: corner == .bottomLeading ? .leading : .trailing)
        .allowsHitTesting(false)
    }

    private var shape: UnevenRoundedRectangle {
        UnevenRoundedRectangle(bottomLeadingRadius: corner == .bottomLeading ? radius : 0,
                               topTrailingRadius: corner == .topTrailing ? radius : 0, style: .continuous)
    }

    /// Chats fill the sidebar down to the switcher.
    private var sidebarSide: some View {
        VStack(spacing: 12) {
            Spacer(minLength: 0)
            ForEach([0.5, 0.7, 0.6], id: \.self) { width in line(width, dot: true) }
        }
        .padding(.horizontal, 14)
        .padding(.bottom, PluginSwitcher.height + ComposerMetrics.edge * 2 + 4)
    }

    /// The chat's first message sits under its header.
    private var chatSide: some View {
        VStack(alignment: .leading, spacing: 10) {
            Spacer().frame(height: 60)
            line(0.45, dot: false)
            line(0.3, dot: false)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 16)
    }

    private func line(_ width: CGFloat, dot: Bool) -> some View {
        HStack(spacing: 8) {
            if dot { Circle().fill(.primary.opacity(0.1)).frame(width: 20, height: 20) }
            GeometryReader { proxy in
                Capsule().fill(.primary.opacity(0.08)).frame(width: proxy.size.width * width, height: 8)
                    .frame(maxHeight: .infinity)
            }
            .frame(height: 20)
        }
    }

    private var sidebarSurface: Color {
        #if os(macOS)
        SidebarFade.surface(scheme)
        #else
        AppBackground.color(scheme)
        #endif
    }
}
