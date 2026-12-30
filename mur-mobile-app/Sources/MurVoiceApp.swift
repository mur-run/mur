import SwiftUI

@main
struct MurVoiceApp: App {
    @State private var model = AppModel()
    /// The Mac a link asked to pair with, until the user answers.
    @State private var offered: PairingInfo?

    var body: some Scene {
        WindowGroup {
            ContentView()
                .environment(model)
                .onOpenURL { offered = Self.offer(from: $0) }
                // Any page or app can open such a link, and pairing sends what
                // the user says to the Mac it names.
                .alert(
                    "Pair with the Mac at \(offered?.host ?? "")?",
                    isPresented: Binding(
                        get: { offered != nil }, set: { if !$0 { offered = nil } }),
                    presenting: offered
                ) { mac in
                    Button("Pair") { model.pair(mac) }
                    Button("Cancel", role: .cancel) {}
                } message: { _ in
                    Text("Continue only if you just ran `mur agent pair` on that Mac.")
                }
        }
    }

    /// Reads `mur://pair?host=HOST&port=PORT&token=…&agent=AGENT&wid=…&did=…`.
    private static func offer(from url: URL) -> PairingInfo? {
        guard url.scheme == "mur", url.host == "pair",
              var link = URLComponents(url: url, resolvingAgainstBaseURL: false),
              let host = link.queryItems?.first(where: { $0.name == "host" })?.value,
              let port = link.queryItems?.first(where: { $0.name == "port" })?.value
        else { return nil }
        link.scheme = "mur-pair"
        link.host = host
        link.port = Int(port)
        link.path = "/"
        return link.string.flatMap(PairingInfo.init(uri:))
    }
}
