import SwiftUI

/// Which ends of a vertical scroller have more past them, so a row at rest is never faded.
struct ScrollEdges: Equatable {
    var above = false
    var below = false

    init() {}

    init(_ geometry: ScrollGeometry) {
        let furthest = geometry.contentSize.height + geometry.contentInsets.bottom - geometry.containerSize.height
        above = geometry.contentOffset.y + geometry.contentInsets.top > 1
        below = furthest - geometry.contentOffset.y > 1
    }
}

/// Fades a vertical scroller into its surface wherever more lies past its top or bottom.
private struct ColumnFade: ViewModifier {
    @State private var edges = ScrollEdges()
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    func body(content: Content) -> some View {
        content
            .onScrollGeometryChange(for: ScrollEdges.self) { ScrollEdges($0) } action: { _, value in edges = value }
            .mask {
                VStack(spacing: 0) {
                    edge(edges.above, from: .top, to: .bottom)
                    Color.black
                    edge(edges.below, from: .bottom, to: .top)
                }
            }
            .animation(Motion.quick.unless(reduceMotion), value: edges)
    }

    private func edge(_ fades: Bool, from start: UnitPoint, to end: UnitPoint) -> some View {
        LinearGradient(colors: [fades ? .clear : .black, .black], startPoint: start, endPoint: end).frame(height: 28)
    }
}

extension View {
    func columnFade() -> some View { modifier(ColumnFade()) }
}
