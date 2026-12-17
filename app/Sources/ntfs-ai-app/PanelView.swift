import SwiftUI
import UniformTypeIdentifiers
import NtfsAIKit

/// Amber means "this is the next step". There is never more than one per drive.
struct MainButton: ButtonStyle {
    var wide = true
    func makeBody(configuration c: Configuration) -> some View {
        c.label.font(.body.weight(.semibold)).lineLimit(1).foregroundStyle(Brand.ink)
            .padding(.horizontal, 9).padding(.vertical, 8).frame(maxWidth: wide ? .infinity : nil)
            .background(RoundedRectangle(cornerRadius: 9).fill(Brand.amber)).brightness(c.isPressed ? -0.08 : 0)
            .contentShape(RoundedRectangle(cornerRadius: 9))
    }
}
struct QuietButton: ButtonStyle {
    var wide = true
    func makeBody(configuration c: Configuration) -> some View {
        c.label.font(.body.weight(.medium)).lineLimit(1)
            .padding(.horizontal, 9).padding(.vertical, 8).frame(maxWidth: wide ? .infinity : nil)
            .background(RoundedRectangle(cornerRadius: 9).fill(Color.primary.opacity(c.isPressed ? 0.16 : 0.08)))
            .contentShape(RoundedRectangle(cornerRadius: 9))
    }
}

struct PanelView: View {
    @ObservedObject var model: PanelModel
    @Environment(\.colorScheme) private var scheme
    @State private var rowsHeight: CGFloat = 300

    var body: some View {
        VStack(spacing: 0) {
            if model.needsAccess { AccessView(model: model) } else { drives }
            footer
        }
        .frame(width: 340)
        // Reaches past the edges so the popover's little arrow has the same color.
        .background((scheme == .dark ? Brand.ink : Brand.paper).padding(-60))
    }

    @ViewBuilder private var drives: some View {
        let all = model.shown
        if all.isEmpty {
            VStack(spacing: 16) {
                DriveArt(art: .resting, height: 84).opacity(0.45)
                Text(model.lookFailed ? Words.lookFailed : model.looked ? Words.empty : Words.looking).font(.title3)
                if model.lookFailed { Button("Try again") { model.refresh() }.buttonStyle(QuietButton(wide: false)) }
            }
            .frame(maxWidth: .infinity).padding(.top, 34).padding(.bottom, 22)
        } else if all.count == 1 {
            OneDrive(card: all[0].card) { model.press($0, all[0].id) }
        } else {
            ScrollView {
                VStack(spacing: 0) {
                    ForEach(all) { s in
                        if s.id != all[0].id { Divider().padding(.leading, 76).padding(.trailing, 18) }
                        DriveRow(card: s.card) { model.press($0, s.id) }
                    }
                }
                .padding(.top, 8)
                .background(GeometryReader { g in
                    Color.clear.onAppear { rowsHeight = g.size.height }.onChange(of: g.size.height) { rowsHeight = $0 }
                })
            }
            .frame(height: min(600, rowsHeight))
        }
    }

    private var footer: some View {
        HStack {
            if model.needsAccess { Button("Not now") { model.skipAccess() }.buttonStyle(.plain).font(.callout).foregroundStyle(.secondary) }
            if let q = model.quitNote { Text(q).font(.callout).foregroundStyle(.secondary) }
            Spacer()
            Menu {
                Toggle("Open at login", isOn: Binding(get: { model.loginOn }, set: { _ in model.toggleLogin() })).disabled(!model.loginAvailable)
                Toggle("Show when I plug in a drive", isOn: $model.showOnPlugIn)
                Divider()
                Button("About ntfs-ai") { model.about() }
                Button("Quit") { NSApp.terminate(nil) }
            } label: { Image(systemName: "gearshape").font(.system(size: 14)).foregroundStyle(.secondary) }
            .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize().accessibilityLabel("Settings")
        }
        .padding(.horizontal, 14).padding(.bottom, 12).padding(.top, 2)
    }
}

/// The usual case: one drive, so it gets the whole panel.
struct OneDrive: View {
    var card: Card
    var press: (Act) -> Void
    var body: some View {
        VStack(spacing: 0) {
            DriveArt(art: card.art, height: 104).help(card.hint).padding(.top, 30).padding(.bottom, 18)
            Text(card.name).font(.system(size: 25, weight: .semibold, design: .serif)).lineLimit(2).multilineTextAlignment(.center)
            Text(card.line).font(.title3).foregroundStyle(card.art == .attention ? .primary : .secondary).multilineTextAlignment(.center).padding(.top, 3)
            if let t = card.text {
                Text(t).font(.body).foregroundStyle(.secondary).multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true).padding(.top, 8)
            }
            Buttons(card: card, press: press).padding(.top, 20)
            Details(text: card.details, press: press)
        }
        .padding(.horizontal, 26).padding(.bottom, 6).frame(maxWidth: .infinity)
        .accessibilityElement(children: .contain)
    }
}

/// Several drives: the same card, lying down.
struct DriveRow: View {
    var card: Card
    var press: (Act) -> Void
    private var isOpen: Bool { card.art == .open || card.art == .changing }
    var body: some View {
        HStack(alignment: .top, spacing: 16) {
            // Side by side, different pictures raise a question. The same one, and a green dot for open.
            DriveArt(art: isOpen ? .resting : card.art, height: 48).help(card.hint).padding(.top, 4)
            VStack(alignment: .leading, spacing: 2) {
                Text(card.name).font(.system(size: 17, weight: .semibold, design: .serif)).lineLimit(1)
                HStack(spacing: 6) {
                    if isOpen { Circle().fill(Brand.teal).frame(width: 8, height: 8).accessibilityHidden(true) }
                    Text(card.line).font(.body).foregroundStyle(card.art == .attention ? .primary : .secondary).fixedSize(horizontal: false, vertical: true)
                }
                .help(card.hint)
                if let t = card.text { Text(t).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true).padding(.top, 3) }
                Buttons(card: card, press: press).padding(.top, 9)
                Details(text: card.details, press: press)
            }
        }
        .padding(.horizontal, 22).padding(.vertical, 14).frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .contain)
    }
}
struct Buttons: View {
    var card: Card
    var press: (Act) -> Void
    var body: some View {
        if card.main != nil || card.other != nil || !card.more.isEmpty {
            HStack(spacing: 8) {
                // Return never presses anything here: no button that changes a drive is a default.
                if let o = card.other { Button(o.title) { press(o.act) }.buttonStyle(QuietButton()).help(o.act.hint) }
                if let m = card.main { Button(m.title) { press(m.act) }.buttonStyle(MainButton()).help(m.act.hint) }
                if !card.more.isEmpty {
                    Menu { ForEach(card.more, id: \.act) { c in Button(c.title) { press(c.act) } } }
                        label: { Image(systemName: "ellipsis").frame(width: 14, height: 20) }
                        .menuStyle(.borderlessButton).menuIndicator(.hidden).fixedSize()
                        .padding(.horizontal, 9).padding(.vertical, 7)
                        .background(RoundedRectangle(cornerRadius: 9).fill(Color.primary.opacity(0.08)))
                        .accessibilityLabel("More for \(card.name)")
                }
            }
        }
    }
}

/// The exact technical words, for whoever is helping. Closed until asked for.
struct Details: View {
    var text: String?
    var press: (Act) -> Void
    @State private var open = false
    var body: some View {
        if let text {
            VStack(alignment: .leading, spacing: 6) {
                Button(open ? "Hide details" : "Details") { open.toggle() }.buttonStyle(.plain).font(.callout).foregroundStyle(.secondary).underline()
                if open {
                    Text(text).font(.caption).foregroundStyle(.secondary).textSelection(.enabled).fixedSize(horizontal: false, vertical: true)
                    Button("Copy") { press(.copyDetails) }.buttonStyle(QuietButton(wide: false)).font(.callout)
                }
            }
            .frame(maxWidth: .infinity, alignment: .leading).padding(.top, 12)
        }
    }
}

/// The only setup there is. It closes itself as soon as the switch is on.
struct AccessView: View {
    @ObservedObject var model: PanelModel
    @Environment(\.accessibilityReduceMotion) private var still
    @State private var on = false
    var body: some View {
        let w = Words.access(afterUpdate: model.updated)
        VStack(spacing: 0) {
            // A picture of exactly what to look for.
            HStack(spacing: 10) {
                Image(nsImage: NSApp.applicationIconImage).resizable().frame(width: 30, height: 30)
                Text("ntfs-ai").font(.body)
                Spacer()
                Capsule().fill(on ? Color.accentColor : Color.primary.opacity(0.2)).frame(width: 38, height: 22)
                    .overlay(Circle().fill(.white).padding(2), alignment: on ? .trailing : .leading)
            }
            .padding(.horizontal, 14).padding(.vertical, 10)
            .background(RoundedRectangle(cornerRadius: 10).fill(Color.primary.opacity(0.06)))
            .padding(.top, 28).padding(.bottom, 22).accessibilityHidden(true)
            .onAppear { if still { on = true } else { withAnimation(.easeInOut(duration: 0.4).delay(0.9)) { on = true } } }
            Text(w.title).font(.system(size: 21, weight: .semibold, design: .serif)).multilineTextAlignment(.center)
            Text(w.text).font(.body).foregroundStyle(.secondary).multilineTextAlignment(.center).fixedSize(horizontal: false, vertical: true).padding(.top, 8)
            Button(w.go) { model.openAccessSettings() }.buttonStyle(MainButton()).padding(.top, 20)
            HStack(spacing: 10) {
                Image(nsImage: NSApp.applicationIconImage).resizable().frame(width: 36, height: 36)
                Text(w.drag).font(.callout).foregroundStyle(.secondary).fixedSize(horizontal: false, vertical: true)
            }
            .padding(.top, 16).onDrag { NSItemProvider(object: Bundle.main.bundleURL as NSURL) }
            .accessibilityLabel("\(w.drag). Or use the plus button in Settings and choose ntfs-ai.")
        }
        .padding(.horizontal, 26).padding(.bottom, 8)
    }
}
