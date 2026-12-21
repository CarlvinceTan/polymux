import Foundation

extension Agent: Identifiable {
    /// An unset policy is auto.
    public var fallbacks: AgentFallback { fallback ?? AgentFallback(mode: AgentFallbackMode.auto) }
}

extension FallbackModel: Identifiable {
    public var id: String { provider + "/" + model }
}
extension Provider: Identifiable {}
extension [Provider] {
    /// The reasoning levels a model supports; empty when they aren't known.
    public func levels(provider: String, model: String) -> [String] {
        first { $0.id == provider }?.models.first { $0.id == model }?.reasoning ?? []
    }
}
extension Thread: Identifiable {
    public var isGroup: Bool { id != agentID && task == nil }
    public var isTask: Bool { task != nil }
    /// A finished task never counts as working, even if a last turn is still ending.
    public var isWorking: Bool {
        guard let task, task.status != TaskInfoStatus.done else { return false }
        return task.workers > 0 || runs.contains { [RunStatus.queued, RunStatus.running, RunStatus.waitingPeer, RunStatus.resuming].contains($0.status) }
    }
    public var participantIDs: [String] { agentIDs.isEmpty ? [agentID] : agentIDs }
}
extension MessageStatus {
    /// Client-only: a send the outbox stopped retrying.
    public static let failed = "failed"
}
extension Reaction {
    public static let emojis = ["❤️", "👍", "👎", "😂", "‼️", "❓"]
    /// Apple's starting recents, minus the fixed tapbacks; fills the row until there is history.
    public static let defaultRecents = ["😍", "😒", "👌", "😊", "😘"]

    private static let emoji18: Set<UInt32> = [
        0x1F6D9, 0x1FA8B, 0x1FA8C, 0x1FA8D, 0x1FACC, 0x1FADD, 0x1FAEB, 0x1FAF9, 0x1FAFA
    ]

    public static func isEmoji(_ text: String, version: Int = 17) -> Bool {
        let scalars = text.unicodeScalars
        guard text.utf8.count <= 128, let first = scalars.first else { return false }
        // Unicode 18 adds nine standalone emoji and five tones for each sideways thumb.
        if emoji18.contains(first.value) {
            guard version == 18 else { return false }
            if scalars.count == 1 { return true }
            guard first.value == 0x1FAF9 || first.value == 0x1FAFA,
                  scalars.count == 2, let tone = scalars.last else { return false }
            return (0x1F3FB...0x1F3FF).contains(tone.value)
        }
        guard text.count == 1, first.properties.isEmoji else { return false }
        guard first.value > 127 || text.unicodeScalars.contains(where: { $0.value == 0x20E3 }) else { return false }
        return scalars.allSatisfy {
            ($0.properties.isEmoji && !emoji18.contains($0.value))
                || [0x200D, 0x20E3, 0xFE0E, 0xFE0F].contains($0.value)
                || (0xE0020...0xE007F).contains($0.value)
        }
    }

    public static func suggestions(recent: [String], version: Int = 17) -> [String] {
        var choices: [String] = []
        for emoji in recent where isEmoji(emoji, version: version) && !emojis.contains(emoji) {
            if !choices.contains(emoji) { choices.append(emoji) }
            if choices.count == 5 { break }
        }
        return choices
    }
}
extension Message: Identifiable {
    public var text: String { parts.compactMap(\.text).joined() }
    public var attachments: [Attachment] { parts.compactMap(\.attachment) }
    public var date: Date { WireDate.parse(createdAt) ?? .distantPast }
    public var replyContext: ReplyContext {
        ReplyContext(messageID: id, role: role, text: text, attachment: attachments.first, agentID: agentID)
    }

    public func replyContext(part index: Int) -> ReplyContext? {
        guard parts.indices.contains(index) else { return nil }
        let part = parts[index]
        switch part.kind {
        case PartKind.text:
            guard let text = part.text, !text.isEmpty else { return nil }
            return ReplyContext(messageID: id, role: role, text: text, agentID: agentID, partIndex: Int64(index))
        case PartKind.attachment:
            guard let attachment = part.attachment else { return nil }
            return ReplyContext(messageID: id, role: role, attachment: attachment, agentID: agentID, partIndex: Int64(index))
        default:
            return nil
        }
    }
}
extension Attachment: Identifiable {}
extension Attachment {
    /// The composer's file while the upload is still in flight. Server attachments never use file URLs.
    public var localURL: URL? {
        let file = URL(string: url)
        return file?.isFileURL == true ? file : nil
    }
}
extension SearchHit: Identifiable {
    public var id: String { message.id }
}

extension ChoiceAnswer {
    /// Recorded instead of an option id when the user skips a question card.
    public static let dismissed = "_dismissed"
}

public enum WireDate {
    private static let lock = NSLock()
    private nonisolated(unsafe) static let parsed = NSCache<NSString, NSDate>()
    private nonisolated(unsafe) static let fractional: ISO8601DateFormatter = {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        formatter.timeZone = .gmt
        return formatter
    }()
    private nonisolated(unsafe) static let plain: ISO8601DateFormatter = {
        let formatter = ISO8601DateFormatter()
        formatter.formatOptions = [.withInternetDateTime]
        formatter.timeZone = .gmt
        return formatter
    }()

    public static func string(_ date: Date = .now) -> String {
        lock.lock()
        defer { lock.unlock() }
        return fractional.string(from: date)
    }

    /// Remembers each result: a transcript reads every message's date on each update.
    public static func parse(_ value: String) -> Date? {
        let key = value as NSString
        if let date = parsed.object(forKey: key) { return date as Date }
        lock.lock()
        defer { lock.unlock() }
        guard let date = fractional.date(from: value) ?? plain.date(from: value) else { return nil }
        parsed.setObject(date as NSDate, forKey: key)
        return date
    }
}

/// A composer file handed to `ChatStore.send` before the server knows about it.
public struct LocalFile: Identifiable, Hashable, Sendable {
    public let id: String
    public let url: URL
    public let name: String
    public let kind: String
    public let mimeType: String
    public let size: Int64

    public init(id: String = UUID().uuidString, url: URL, name: String? = nil, kind: String = "",
                mimeType: String = "", size: Int64 = 0) {
        self.id = id
        self.url = url
        self.name = name ?? url.lastPathComponent
        self.kind = kind
        self.mimeType = mimeType
        self.size = size
    }

    /// The optimistic attachment the bubble renders until the upload replaces it.
    public var placeholder: Attachment {
        Attachment(id: id, kind: kind, name: name, mimeType: mimeType, size: size,
                   url: url.absoluteString, indexingState: AttachmentIndexingState.pending)
    }
}

public enum ClientError: LocalizedError, Sendable {
    case response(Int, String)
    case invalidURL
    case invalidResponse
    case unavailable
    case cache(String)
    case gap(expected: Int64, actual: Int64)

    public var errorDescription: String? {
        switch self {
        case let .response(_, message): message
        case .invalidURL: "The server address is invalid."
        case .invalidResponse: "The server returned an unexpected response."
        case .unavailable: "Couldn’t complete this request."
        case let .cache(message): "Local cache: \(message)"
        case let .gap(expected, actual): "Conversation replay skipped event \(expected) and received \(actual)."
        }
    }
}
