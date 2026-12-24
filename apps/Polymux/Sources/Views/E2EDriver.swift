#if DEBUG
import Foundation

// The channel's one hook: `if E2EDriver.handle(command, request, reply: reply) { return }` in its command switch's
// default. Returns true when it answered: frames, size, window, resize, fullscreen, orient, container, env, focus,
// reset or probe. Each command lives in E2EFrames.swift or E2EGeometry.swift.
@MainActor
enum E2EDriver {
    static func handle(_ command: String, _ request: [String: Any], reply: @escaping ([String: Any]) -> Void) -> Bool {
        switch command {
        case "frames": reply(E2EFrames.handle(request))
        case "size": reply(E2EGeometry.size())
        case "window": reply(E2EGeometry.setSize(request))
        case "resize": E2EGeometry.resize(request, reply: reply)
        case "fullscreen": E2EGeometry.fullscreen(request, reply: reply)
        case "orient": reply(E2EGeometry.orient(request))
        case "container": reply(E2EGeometry.container(request))
        case "env": reply(E2EGeometry.environment(request))
        case "focus": reply(E2EGeometry.focus(request))
        case "reset": reply(E2EGeometry.reset())
        case "probe": reply(E2EGeometry.probe(request))
        default: return false
        }
        return true
    }
}

#endif
