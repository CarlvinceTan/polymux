import Foundation

/// Editable profile fields, preserving local changes when the server updates them.
public struct ProfileValues: Codable, Equatable, Sendable {
    public var name: String
    public var role: String
    public var prompt: String

    public init(name: String, role: String, prompt: String = "") {
        self.name = name
        self.role = role
        self.prompt = prompt
    }

    public var cleaned: Self {
        Self(name: Self.clean(name), role: Self.clean(role), prompt: Self.clean(prompt))
    }

    /// A missing field leaves the server value alone; an empty string clears it.
    public func changes(from saved: Self) -> UpdateAgentRequest? {
        let current = cleaned, previous = saved.cleaned
        guard current != previous else { return nil }
        return UpdateAgentRequest(name: current.name == previous.name ? nil : name,
                                  role: current.role == previous.role ? nil : role,
                                  prompt: current.prompt == previous.prompt ? nil : prompt)
    }

    public func merging(_ update: Self, saved: Self) -> Self {
        let local = changes(from: saved)
        return Self(name: local?.name == nil && update.name != saved.name ? update.name : name,
                    role: local?.role == nil && update.role != saved.role ? update.role : role,
                    prompt: local?.prompt == nil && update.prompt != saved.prompt ? update.prompt : prompt)
    }

    private static func clean(_ value: String) -> String { value.trimmingCharacters(in: .whitespacesAndNewlines) }
}
