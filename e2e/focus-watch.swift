// Watches which app is in front, from outside and with no permission: NSWorkspace's activation notifications
// catch brief activations, a 50 ms poll catches the rest. Prints "front <pid>" on each change and "beat" every
// 100 ms, so a stalled watcher is noticed. Usage: focus-watch
import AppKit

setvbuf(stdout, nil, _IOLBF, 0)
var last: pid_t = -1
func report(_ pid: pid_t?) {
    guard let pid, pid != last else { return }
    last = pid
    print("front \(pid)")
}
let workspace = NSWorkspace.shared
workspace.notificationCenter.addObserver(forName: NSWorkspace.didActivateApplicationNotification, object: nil, queue: .main) { note in
    let app = note.userInfo?[NSWorkspace.applicationUserInfoKey] as? NSRunningApplication
    // Always reported, even when the poll already saw it, so a quick away-and-back still shows.
    if let pid = app?.processIdentifier { last = pid; print("front \(pid)") }
}
report(workspace.frontmostApplication?.processIdentifier)
var ticks = 0
Timer.scheduledTimer(withTimeInterval: 0.05, repeats: true) { _ in
    report(workspace.frontmostApplication?.processIdentifier)
    ticks += 1
    if ticks % 2 == 0 { print("beat") }
}
// Ends with the runner, which closes our stdin.
FileHandle.standardInput.readabilityHandler = { handle in
    if handle.availableData.isEmpty { exit(0) }
}
RunLoop.main.run()
