import Testing
@testable import PolymuxKit

struct ReactionTests {
    @Test func unicode18Reactions() {
        let thumbs = ["\u{1FAF9}", "\u{1FAFA}"]
        let additions = ["\u{1F6D9}", "\u{1FA8B}", "\u{1FA8C}", "\u{1FA8D}", "\u{1FACC}", "\u{1FADD}", "\u{1FAEB}"]
            + thumbs.flatMap { thumb in ["", "🏻", "🏼", "🏽", "🏾", "🏿"].map { thumb + $0 } }
        for emoji in additions {
            #expect(!Reaction.isEmoji(emoji))
            #expect(Reaction.isEmoji(emoji, version: 18))
        }
        for invalid in ["\u{1FAEB}🏻", "\u{1FAF9}🏻🏻", "\u{1FAFA}\u{FE0F}", "👍\u{200D}\u{1FAEB}"] {
            #expect(!Reaction.isEmoji(invalid, version: 18))
        }
        let recent = thumbs + ["🦁"]
        #expect(Reaction.suggestions(recent: recent) == ["🦁"])
        #expect(Reaction.suggestions(recent: recent, version: 18) == recent)
    }

    @Test(arguments: ["👍", "❤️", "‼️", "🦁", "👍🏽", "👩🏽‍💻", "👨‍👩‍👧‍👦", "🇦🇺", "1️⃣"])
    func emojiAccepted(emoji: String) {
        #expect(Reaction.isEmoji(emoji))
    }

    @Test(arguments: ["", "hello", "a", "1", "$", "👍👍", "👍 ", "👍\n", "👍\u{0301}", "👍" + String(repeating: "\u{FE0F}", count: 50)])
    func textRejected(text: String) {
        #expect(!Reaction.isEmoji(text))
    }

    @Test func recentChoices() {
        #expect(Reaction.suggestions(recent: ["👩🏽‍💻", "👍", "👩🏽‍💻", "🦁", "not emoji", "🎉"] + Reaction.defaultRecents) == ["👩🏽‍💻", "🦁", "🎉", "😍", "😒"])
    }
}
