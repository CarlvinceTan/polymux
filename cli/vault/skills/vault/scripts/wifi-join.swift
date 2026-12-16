// Run with `swift wifi-join.swift SSID` (the interpreter, not swiftc: see wifi-join).
// Reads the password from stdin.
import CoreWLAN

let ssid = CommandLine.arguments[1]
let password = readLine() ?? ""
guard let iface = CWWiFiClient.shared().interface() else { print("no Wi-Fi interface"); exit(1) }
guard let network = (try? iface.scanForNetworks(withName: ssid))?.first else {
    print("not found: \(ssid) (for the iPhone hotspot, the phone must be broadcasting)")
    exit(1)
}
do {
    try iface.associate(to: network, password: password)
    print("joined \(ssid)")
} catch {
    print("failed: \(error)")
    exit(1)
}
