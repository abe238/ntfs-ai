import SwiftUI
import NtfsAIKit

enum Brand {
    static let ink = Color(red: 0x10/255, green: 0x1B/255, blue: 0x2D/255)
    static let paper = Color(red: 0xFF/255, green: 0xFD/255, blue: 0xFA/255)
    static let navy = Color(red: 0x1D/255, green: 0x2F/255, blue: 0x4A/255)
    static let amber = Color(red: 0xF2/255, green: 0xA5/255, blue: 0x41/255)
    static let cream = Color(red: 0xFB/255, green: 0xF3/255, blue: 0xE4/255)
    static let teal = Color(red: 0x2B/255, green: 0xA3/255, blue: 0x9A/255)
    static let rose = Color(red: 0xD9/255, green: 0x77/255, blue: 0x6B/255)
}

struct Sparkle: Shape {
    func path(in r: CGRect) -> Path {
        let c = CGPoint(x: r.midX, y: r.midY), k = min(r.width, r.height) * 0.1
        var p = Path()
        p.move(to: CGPoint(x: r.midX, y: r.minY))
        for (end, bend) in [(CGPoint(x: r.maxX, y: r.midY), CGPoint(x: c.x + k, y: c.y - k)), (CGPoint(x: r.midX, y: r.maxY), CGPoint(x: c.x + k, y: c.y + k)),
                            (CGPoint(x: r.minX, y: r.midY), CGPoint(x: c.x - k, y: c.y + k)), (CGPoint(x: r.midX, y: r.minY), CGPoint(x: c.x - k, y: c.y - k))] {
            p.addQuadCurve(to: end, control: bend)
        }
        return p
    }
}

/// The drive from the logo. Its look is the state: still, spinning, lit up, or safe to take.
struct DriveArt: View {
    var art: Art
    var height: CGFloat
    @Environment(\.accessibilityReduceMotion) private var still
    @State private var turned = false

    private var lit: Bool { art == .open || art == .changing }

    var body: some View {
        let h = height, w = h * 0.74, u = h / 100
        ZStack {
            RoundedRectangle(cornerRadius: 6 * u).fill(Brand.cream)
            RoundedRectangle(cornerRadius: 6 * u).strokeBorder(Brand.navy, lineWidth: max(1, 2.6 * u))
            platter(u).offset(y: -12 * u)
            Capsule().fill(Brand.teal).frame(width: 6 * u, height: 34 * u)
                .overlay(Circle().fill(Brand.navy).frame(width: 12 * u).overlay(Circle().fill(Brand.teal).frame(width: 6 * u)), alignment: .bottom)
                .rotationEffect(.degrees(lit || art == .working ? 38 : 8), anchor: .bottom)
                .offset(x: -13 * u, y: 14 * u)
                .animation(still ? nil : .spring(duration: 0.5), value: art)
        }
        .frame(width: w, height: h)
        .opacity(art == .resting ? 0.92 : 1)
        .overlay(alignment: .topTrailing) {
            if lit {
                Sparkle().fill(Brand.amber).frame(width: 34 * u, height: 34 * u).offset(x: 17 * u, y: -14 * u)
                    .transition(still ? .opacity : .scale(scale: 0.2).combined(with: .opacity))
            }
        }
        .overlay(alignment: .bottomTrailing) {
            if art == .safe { badge("checkmark", Brand.teal, u) } else if art == .attention { badge("exclamationmark", Brand.amber, u) }
        }
        .animation(still ? nil : .spring(duration: 0.5, bounce: 0.35), value: art)
        .accessibilityHidden(true)   // the words beside it say the same
    }

    private func platter(_ u: CGFloat) -> some View {
        ZStack {
            Circle().fill(Brand.navy).frame(width: 62 * u)
            Circle().fill(Brand.cream).frame(width: 55 * u)
            // One mark on the platter, so a turn can be seen.
            Circle().trim(from: 0.06, to: 0.2).stroke(Brand.amber, style: StrokeStyle(lineWidth: 3 * u, lineCap: .round)).frame(width: 40 * u)
                .opacity(art == .working ? 1 : 0)
                .rotationEffect(.degrees(turned ? 360 : 0))
                .animation(art == .working && !still ? .linear(duration: 1.1).repeatForever(autoreverses: false) : nil, value: turned)
            Circle().fill(Brand.navy).frame(width: 18 * u)
            Circle().fill(Brand.cream).frame(width: 6 * u)
        }
        .onAppear { turned = art == .working }
        .onChange(of: art) { turned = $0 == .working }
    }

    private func badge(_ symbol: String, _ color: Color, _ u: CGFloat) -> some View {
        Image(systemName: symbol).font(.system(size: 18 * u, weight: .heavy)).foregroundStyle(color == Brand.teal ? .white : Brand.ink)
            .frame(width: 36 * u, height: 36 * u).background(Circle().fill(color)).overlay(Circle().strokeBorder(Brand.cream, lineWidth: 2.5 * u))
            .offset(x: 14 * u, y: 8 * u).transition(still ? .opacity : .scale)
    }
}
