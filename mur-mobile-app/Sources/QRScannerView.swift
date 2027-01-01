import SwiftUI
import AVFoundation

/// Parsed contents of a `mur-pair://host:port/?wid=…&token=…&did=…&agent=…&v=2`
/// pairing link.
struct PairingInfo: Equatable {
    let host: String
    let port: UInt16
    /// Proves to the Mac that this phone saw its QR. Never transmitted.
    let token: String
    let agent: String
    /// Pairing-window id.
    let wid: String
    /// The Mac's Ed25519 identity, cross-checked during the handshake to bind
    /// the endpoint on the TLS-less LAN.
    let did: String

    init?(uri: String) {
        guard let comps = URLComponents(string: uri),
              comps.scheme == "mur-pair",
              let host = comps.host, !host.isEmpty,
              let port = comps.port, port > 0, port <= 65535
        else { return nil }
        func item(_ name: String) -> String? {
            comps.queryItems?.first { $0.name == name }?.value.flatMap { $0.isEmpty ? nil : $0 }
        }
        guard let token = item("token"), let wid = item("wid"), let did = item("did")
        else { return nil }
        self.host = host
        self.port = UInt16(port)
        self.token = token
        self.agent = item("agent") ?? "mur"
        self.wid = wid
        self.did = did
    }
}

// MARK: - QR Scanner

struct QRScannerView: UIViewControllerRepresentable {
    var onScan: (String) -> Void

    func makeCoordinator() -> Coordinator { Coordinator(onScan: onScan) }
    func makeUIViewController(context: Context) -> ScannerController {
        let vc = ScannerController(); vc.coordinator = context.coordinator; return vc
    }
    func updateUIViewController(_ vc: ScannerController, context: Context) {}

    final class Coordinator: NSObject, AVCaptureMetadataOutputObjectsDelegate {
        let onScan: (String) -> Void
        private var fired = false
        init(onScan: @escaping (String) -> Void) { self.onScan = onScan }

        func metadataOutput(_ output: AVCaptureMetadataOutput,
                            didOutput objects: [AVMetadataObject],
                            from connection: AVCaptureConnection) {
            guard !fired,
                  let obj = objects.first as? AVMetadataMachineReadableCodeObject,
                  let value = obj.stringValue else { return }
            fired = true
            DispatchQueue.main.async { self.onScan(value) }
        }
    }

    final class ScannerController: UIViewController {
        weak var coordinator: Coordinator?
        private let session = AVCaptureSession()
        private var preview: AVCaptureVideoPreviewLayer?

        override func viewDidLoad() {
            super.viewDidLoad()
            view.backgroundColor = .black
            guard let device = AVCaptureDevice.default(for: .video),
                  let input = try? AVCaptureDeviceInput(device: device),
                  session.canAddInput(input) else { return }
            session.addInput(input)
            let output = AVCaptureMetadataOutput()
            guard session.canAddOutput(output) else { return }
            session.addOutput(output)
            output.setMetadataObjectsDelegate(coordinator, queue: .main)
            output.metadataObjectTypes = [.qr]
            let layer = AVCaptureVideoPreviewLayer(session: session)
            layer.videoGravity = .resizeAspectFill
            layer.frame = view.layer.bounds
            view.layer.addSublayer(layer)
            self.preview = layer
        }
        override func viewWillAppear(_ animated: Bool) {
            super.viewWillAppear(animated)
            if !session.isRunning { DispatchQueue.global(qos: .userInitiated).async { self.session.startRunning() } }
        }
        override func viewWillDisappear(_ animated: Bool) {
            super.viewWillDisappear(animated)
            if session.isRunning { session.stopRunning() }
        }
        override func viewDidLayoutSubviews() {
            super.viewDidLayoutSubviews()
            preview?.frame = view.layer.bounds
        }
    }
}

// MARK: - Pairing Sheet

struct PairingSheet: View {
    var onPaired: (PairingInfo) -> Void
    @Environment(\.dismiss) private var dismiss
    @State private var link = ""
    @State private var scanError: String?

    var body: some View {
        NavigationStack {
            VStack(spacing: 0) {
                QRScannerView(onScan: use)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .overlay(alignment: .top) {
                    Text("Scan the QR from `mur agent pair` on your Mac")
                        .font(.callout).padding(8)
                        .background(.ultraThinMaterial, in: Capsule())
                        .padding(.top, 12)
                }

                Form {
                    Section("Or paste the link it prints") {
                        TextField("mur-pair://…", text: $link)
                            .textInputAutocapitalization(.never).autocorrectionDisabled()
                        Button("Pair") { use(link.trimmingCharacters(in: .whitespacesAndNewlines)) }
                            .disabled(link.isEmpty)
                    }
                    if let e = scanError { Text(e).foregroundStyle(.red).font(.footnote) }
                }
                .frame(height: 300)
            }
            .navigationTitle("Pair with MUR")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar { ToolbarItem(placement: .cancellationAction) { Button("Close") { dismiss() } } }
        }
    }

    private func use(_ uri: String) {
        guard let info = PairingInfo(uri: uri) else {
            scanError = "That isn't a MUR pairing code."
            return
        }
        onPaired(info)
        dismiss()
    }
}
