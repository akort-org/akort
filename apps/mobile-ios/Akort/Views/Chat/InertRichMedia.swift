import Foundation
import SwiftUI
#if canImport(CoreGraphics)
import CoreGraphics
#endif
#if canImport(ImageIO)
import ImageIO
#endif
#if canImport(UIKit)
import UIKit
#endif

public enum InertMediaBlockReason: String, Equatable, Sendable {
    case scriptOrActiveHtml
    case externalNetworkUri
    case localFileUri
    case appBridgeUri
    case unsupportedScheme
    case exceedsByteCap
    case exceedsPixelCap
    case missingIntegrity
    case unsupportedMediaType

    public func localizedDescription(for reference: String) -> String {
        switch self {
        case .scriptOrActiveHtml:
            String.localizedStringWithFormat(
                String(localized: "chat.media.blocked.script_html", table: "Chat"),
                reference
            )
        case .externalNetworkUri:
            String.localizedStringWithFormat(
                String(localized: "chat.media.blocked.external_network", table: "Chat"),
                reference
            )
        case .localFileUri:
            String.localizedStringWithFormat(
                String(localized: "chat.media.blocked.local_file", table: "Chat"),
                reference
            )
        case .appBridgeUri:
            String.localizedStringWithFormat(
                String(localized: "chat.media.blocked.app_bridge", table: "Chat"),
                reference
            )
        case .unsupportedScheme:
            String.localizedStringWithFormat(
                String(localized: "chat.media.blocked.unsupported_scheme", table: "Chat"),
                reference
            )
        case .exceedsByteCap:
            String.localizedStringWithFormat(
                String(localized: "chat.artifact.byte_cap_exceeded", table: "Chat"),
                "\(InertMediaPolicy.maxArtifactBytes)"
            )
        case .exceedsPixelCap:
            String.localizedStringWithFormat(
                String(localized: "chat.artifact.pixel_cap_exceeded", table: "Chat"),
                "\(InertMediaPolicy.maxImagePixelDimension)"
            )
        case .missingIntegrity:
            String(localized: "chat.artifact.missing_integrity", table: "Chat")
        case .unsupportedMediaType:
            String.localizedStringWithFormat(
                String(localized: "chat.artifact.unsupported_type", table: "Chat"),
                reference
            )
        }
    }
}

public enum InertMediaPolicy {
    public static let maxArtifactBytes: UInt64 = maxMobileArtifactBytes
    public static let maxImagePixelDimension: Int = 4096
    // Strictly below 4096^2 (16,777,216) so large square images are capped independently of single-edge limits.
    public static let maxTotalImagePixels: Int64 = 12_000_000
    public static let maxThumbnailPixelSize: Int = 1600
    public static let maxTextPreviewBytes: Int = 65_536

    // SVG is intentionally excluded because it can embed scripts and external references.
    public static let allowedImageMediaTypes: Set<String> = [
        "image/png",
        "image/jpeg",
        "image/jpg",
        "image/webp",
        "image/heic",
        "image/gif"
    ]

    // Allowlisted ImageIO UTIs to stop mislabelled TIFF/DNG/EXR payloads from reaching exotic codecs.
    public static let allowedImageTypeIdentifiers: Set<String> = [
        "public.png",
        "public.jpeg",
        "org.webmproject.webp",
        "public.webp",
        "public.heic",
        "public.heif",
        "com.compuserve.gif"
    ]

    public static func normalizedMediaType(_ raw: String) -> String {
        raw.split(separator: ";", maxSplits: 1)
            .first?
            .trimmingCharacters(in: .whitespacesAndNewlines)
            .lowercased() ?? ""
    }

    public static func isSupportedImageMediaType(_ mediaType: String) -> Bool {
        allowedImageMediaTypes.contains(normalizedMediaType(mediaType))
    }

    public static func isTextPreviewMediaType(_ mediaType: String) -> Bool {
        let normalized = normalizedMediaType(mediaType)
        return normalized.hasPrefix("text/")
            || normalized == "application/json"
            || normalized == "application/xml"
            || normalized == "image/svg+xml"
    }

    public static func isSvgMediaType(_ mediaType: String) -> Bool {
        normalizedMediaType(mediaType) == "image/svg+xml"
    }

    public static func blockedSchemeReason(for rawReference: String) -> InertMediaBlockReason? {
        let trimmed = rawReference.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return .unsupportedScheme }

        // Strip control characters and whitespace before scheme inspection to defeat obfuscation.
        let compact = String(trimmed.unicodeScalars.filter { !CharacterSet.whitespacesAndNewlines.contains($0) && $0.value >= 0x20 })
        let lower = compact.lowercased()

        if lower.hasPrefix("//") {
            return .externalNetworkUri
        }

        if let colonIndex = lower.firstIndex(of: ":") {
            let scheme = String(lower[..<colonIndex])
            if !scheme.isEmpty && scheme.allSatisfy({ $0.isLetter || $0.isNumber || $0 == "+" || $0 == "-" || $0 == "." }) {
                switch scheme {
                case "http", "https", "ws", "wss", "ftp":
                    return .externalNetworkUri
                case "file":
                    return .localFileUri
                case "akort", "akort-bridge", "webkit", "bridge":
                    return .appBridgeUri
                case "javascript", "vbscript", "data", "blob":
                    return .scriptOrActiveHtml
                default:
                    return .unsupportedScheme
                }
            }
        }

        // Default-deny relative or arbitrary paths in rich media tags; images must use AkortBridge artifacts.
        return .localFileUri
    }

    public static func validateAttachment(_ attachment: AttachmentRecord) -> InertMediaBlockReason? {
        guard let artifactId = attachment.artifactId?.trimmingCharacters(in: .whitespacesAndNewlines),
              !artifactId.isEmpty,
              !attachment.sha256.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return .missingIntegrity
        }

        if attachment.byteSize > maxArtifactBytes {
            return .exceedsByteCap
        }

        if let width = attachment.width, let height = attachment.height {
            if let pixelFailure = validateDecodedImageDimensions(width: Int(width), height: Int(height)) {
                return pixelFailure
            }
        }

        return nil
    }

    public static func validateDecodedImageDimensions(width: Int, height: Int) -> InertMediaBlockReason? {
        guard width > 0, height > 0 else {
            return .exceedsPixelCap
        }
        if width > maxImagePixelDimension || height > maxImagePixelDimension {
            return .exceedsPixelCap
        }
        let totalPixels = Int64(width) * Int64(height)
        if totalPixels > maxTotalImagePixels {
            return .exceedsPixelCap
        }
        return nil
    }

    public static func normalizedSha256(_ raw: String) -> String {
        let trimmed = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.lowercased().hasPrefix("sha256:") {
            return String(trimmed.dropFirst("sha256:".count))
        }
        return trimmed
    }
}

public enum PlanNodeResolver {
    @MainActor
    public static func planNodeId(forAgentId agentId: String, in store: AkortMobileStore) -> String? {
        if let direct = store.treeNodes.first(where: { $0.id == agentId })?.planNodeId,
           !direct.isEmpty {
            return direct
        }
        return store.planAdoptions.first(where: { $0.agentId == agentId })?.nodeId
    }

    @MainActor
    public static func agentId(forThreadId threadId: String, in store: AkortMobileStore) -> String? {
        store.treeNodes.first(where: { $0.threadId == threadId })?.id
    }
}

public enum InertDiffLineKind: Equatable, Sendable {
    case hunk
    case addition
    case deletion
    case context
}

public struct InertDiffLine: Equatable, Identifiable, Sendable {
    public let id: String
    public let kind: InertDiffLineKind
    public let text: String

    public init(id: String, kind: InertDiffLineKind, text: String) {
        self.id = id
        self.kind = kind
        self.text = text
    }
}

public enum InertContentBlock: Equatable, Identifiable, Sendable {
    case heading(id: String, level: Int, text: String)
    case paragraph(id: String, text: String)
    case codeBlock(id: String, language: String?, code: String)
    case diffBlock(id: String, lines: [InertDiffLine])
    case inertLink(id: String, label: String, target: String)
    case blockedMedia(id: String, reason: InertMediaBlockReason, label: String)

    public var id: String {
        switch self {
        case .heading(let id, _, _),
             .paragraph(let id, _),
             .codeBlock(let id, _, _),
             .diffBlock(let id, _),
             .inertLink(let id, _, _),
             .blockedMedia(let id, _, _):
            id
        }
    }
}

public enum InertRichMediaParser {
    private static let pairedBlockOpenTags: [(open: String, close: String, label: String)] = [
        ("<script", "</script>", "<script>"),
        ("<iframe", "</iframe>", "<iframe>"),
        ("<style", "</style>", "<style>"),
        ("<svg", "</svg>", "<svg>"),
        ("<object", "</object>", "<object>")
    ]

    private static let activeHtmlTagNames: Set<String> = [
        "script", "iframe", "object", "embed", "svg", "img",
        "style", "link", "meta", "form", "input", "audio",
        "video", "source", "a"
    ]

    private static let activeHtmlTagNameBytes: Set<[UInt8]> = Set(
        activeHtmlTagNames.map { Array($0.utf8) }
    )

    private static let angleAutolinkPrefixes: [(prefix: [UInt8], reason: InertMediaBlockReason?, isLink: Bool)] = [
        (Array("https://".utf8), nil, true),
        (Array("http://".utf8), nil, true),
        (Array("file://".utf8), .localFileUri, false),
        (Array("akort-bridge://".utf8), .appBridgeUri, false),
        (Array("akort://".utf8), .appBridgeUri, false),
        (Array("javascript:".utf8), .scriptOrActiveHtml, false),
        (Array("vbscript:".utf8), .scriptOrActiveHtml, false),
        (Array("data:text/html".utf8), .scriptOrActiveHtml, false)
    ]

    private static let pairedHtmlTagNames: Set<String> = ["script", "iframe", "style", "svg", "object"]

    private static let maxAngleTagSpan = 2048

    public static let maxBlockedNoticesPerMessage: Int = 8
    public static let maxInertLinksPerMessage: Int = 32

    private static let maxCacheEntries = 256

    @MainActor
    private static var parseCache: [String: [InertContentBlock]] = [:]

    @MainActor
    private static var parseCacheOrder: [String] = []

    @MainActor
    public static func cachedParse(_ raw: String) -> [InertContentBlock] {
        if let cached = parseCache[raw] {
            return cached
        }
        let blocks = parse(raw)
        parseCache[raw] = blocks
        parseCacheOrder.append(raw)
        if parseCacheOrder.count > maxCacheEntries {
            let evicted = parseCacheOrder.removeFirst()
            parseCache.removeValue(forKey: evicted)
        }
        return blocks
    }

    public static func parse(_ raw: String) -> [InertContentBlock] {
        let normalized = raw.replacingOccurrences(of: "\r\n", with: "\n")
        let lines = normalized.split(separator: "\n", omittingEmptySubsequences: false).map(String.init)
        var blocks: [InertContentBlock] = []
        var paragraphLines: [String] = []
        var idx = 0
        var blockCounter = 0
        var emittedBlockedCount = 0
        var emittedInertLinkCount = 0
        var seenBlockedKeys: Set<String> = []

        func nextId(_ prefix: String) -> String {
            blockCounter += 1
            return "\(prefix)-\(blockCounter)"
        }

        func flushParagraph() {
            let joined = paragraphLines.joined(separator: "\n").trimmingCharacters(in: .whitespacesAndNewlines)
            paragraphLines.removeAll(keepingCapacity: true)
            if !joined.isEmpty {
                blocks.append(.paragraph(id: nextId("p"), text: joined))
            }
        }

        func appendBlocked(reason: InertMediaBlockReason, label: String) {
            let key = "\(reason.rawValue)|\(label)"
            guard emittedBlockedCount < maxBlockedNoticesPerMessage,
                  seenBlockedKeys.insert(key).inserted else { return }
            emittedBlockedCount += 1
            blocks.append(.blockedMedia(id: nextId("blk"), reason: reason, label: label))
        }

        func appendTrailingArtifacts(_ result: SanitizedLineResult) {
            for link in result.inertLinks {
                guard emittedInertLinkCount < maxInertLinksPerMessage else { break }
                emittedInertLinkCount += 1
                blocks.append(.inertLink(id: nextId("link"), label: link.label, target: link.target))
            }
            for item in result.blocked {
                appendBlocked(reason: item.reason, label: item.label)
            }
        }

        while idx < lines.count {
            let line = lines[idx]
            let trimmed = line.trimmingCharacters(in: .whitespaces)
            let lowerTrimmed = trimmed.lowercased()

            // Fenced code or diff blocks are rendered strictly as inert monospace text.
            if trimmed.hasPrefix("```") {
                flushParagraph()
                let lang = String(trimmed.dropFirst(3)).trimmingCharacters(in: .whitespacesAndNewlines)
                var codeLines: [String] = []
                idx += 1
                while idx < lines.count {
                    if lines[idx].trimmingCharacters(in: .whitespaces).hasPrefix("```") {
                        idx += 1
                        break
                    }
                    codeLines.append(lines[idx])
                    idx += 1
                }
                if lang.lowercased() == "diff" {
                    let diffLines = codeLines.enumerated().map { offset, text in
                        InertDiffLine(id: "diff-\(blockCounter)-\(offset)", kind: classifyDiffLine(text), text: text)
                    }
                    blocks.append(.diffBlock(id: nextId("diff"), lines: diffLines))
                } else {
                    blocks.append(.codeBlock(id: nextId("code"), language: lang.isEmpty ? nil : lang, code: codeLines.joined(separator: "\n")))
                }
                continue
            }

            // Multi-line <script>/<iframe>/<style>/<svg>/<object> suppression ONLY when the line starts with the tag.
            if let paired = pairedBlockStarting(lowerTrimmed) {
                flushParagraph()
                var endIdx = idx
                var foundClose = lowerTrimmed.contains(paired.close)
                while !foundClose && endIdx + 1 < lines.count {
                    endIdx += 1
                    if lines[endIdx].lowercased().contains(paired.close) {
                        foundClose = true
                    }
                }
                appendBlocked(reason: .scriptOrActiveHtml, label: paired.label)
                idx = endIdx + 1
                continue
            }

            if trimmed.isEmpty {
                flushParagraph()
                idx += 1
                continue
            }

            if let heading = parseHeading(trimmed) {
                flushParagraph()
                let sanitizedHeading = sanitizeInlineLine(heading.text)
                if !sanitizedHeading.cleanText.isEmpty {
                    blocks.append(.heading(id: nextId("h"), level: heading.level, text: sanitizedHeading.cleanText))
                }
                appendTrailingArtifacts(sanitizedHeading)
                idx += 1
                continue
            }

            let sanitized = sanitizeInlineLine(line)
            if !sanitized.cleanText.trimmingCharacters(in: .whitespaces).isEmpty {
                paragraphLines.append(sanitized.cleanText)
            }
            if !sanitized.blocked.isEmpty || !sanitized.inertLinks.isEmpty {
                flushParagraph()
                appendTrailingArtifacts(sanitized)
            }
            idx += 1
        }

        flushParagraph()
        return blocks
    }

    private struct SanitizedLineResult {
        var cleanText: String = ""
        var blocked: [(reason: InertMediaBlockReason, label: String)] = []
        var inertLinks: [(label: String, target: String)] = []
    }

    // Strictly O(N) linear inline scanner: preserves inline backticks verbatim, strips active HTML tags / markdown images /
    // dangerous URIs, and keeps surrounding prose intact without quadratic rescanning on long untrusted lines.
    private static func sanitizeInlineLine(_ line: String) -> SanitizedLineResult {
        var result = SanitizedLineResult()
        let chars = Array(line)
        let n = chars.count
        var i = 0
        var cachedNextGt: Int = -1
        var noMoreGt: Bool = false
        var noMoreCloseBracket: Bool = false
        var noMoreCloseParen: Bool = false
        var unmatchedTickLengths: Set<Int> = []
        var unmatchedCloseTags: Set<String> = []

        func nextCloseAngle(after pos: Int) -> Int? {
            if noMoreGt { return nil }
            if cachedNextGt > pos { return cachedNextGt }
            var scan = pos + 1
            while scan < n {
                if chars[scan] == ">" {
                    cachedNextGt = scan
                    return scan
                }
                scan += 1
            }
            noMoreGt = true
            return nil
        }

        func skipDuplicateSpaceAfterRemoval() {
            if result.cleanText.last == " ", i < n, chars[i] == " " {
                i += 1
            }
        }

        while i < n {
            // Preserve inline backtick code spans verbatim as inert text (including internal whitespace).
            if chars[i] == "`" {
                var tickCount = 0
                while i + tickCount < n && chars[i + tickCount] == "`" {
                    tickCount += 1
                }
                let start = i
                i += tickCount
                if !unmatchedTickLengths.contains(tickCount) {
                    var foundClose = false
                    while i < n {
                        if chars[i] == "`" {
                            var closeTicks = 0
                            while i + closeTicks < n && chars[i + closeTicks] == "`" {
                                closeTicks += 1
                            }
                            if closeTicks == tickCount {
                                i += closeTicks
                                foundClose = true
                                break
                            }
                            i += closeTicks
                        } else {
                            i += 1
                        }
                    }
                    if !foundClose {
                        unmatchedTickLengths.insert(tickCount)
                        i = start + tickCount
                    }
                }
                result.cleanText.append(contentsOf: chars[start..<i])
                continue
            }

            // Markdown image: ![alt](target) or reference-style ![alt][ref]
            if !noMoreCloseBracket, chars[i] == "!", i + 1 < n, chars[i + 1] == "[" {
                if let match = parseBracketPair(chars: chars, from: i + 1, noMoreCloseBracket: &noMoreCloseBracket) {
                    let afterBracket = match.endIndex
                    if !noMoreCloseParen, afterBracket < n, chars[afterBracket] == "(",
                       let parenEnd = findMatchingParen(chars: chars, from: afterBracket, noMoreCloseParen: &noMoreCloseParen) {
                        let target = String(chars[(afterBracket + 1)..<parenEnd]).trimmingCharacters(in: .whitespacesAndNewlines)
                        let reason = InertMediaPolicy.blockedSchemeReason(for: target) ?? .unsupportedScheme
                        let label = match.content.isEmpty ? target : match.content
                        result.blocked.append((reason, label))
                        i = parenEnd + 1
                        skipDuplicateSpaceAfterRemoval()
                        continue
                    } else if !noMoreCloseBracket, afterBracket < n, chars[afterBracket] == "[",
                              let refMatch = parseBracketPair(chars: chars, from: afterBracket, noMoreCloseBracket: &noMoreCloseBracket) {
                        let label = match.content.isEmpty ? refMatch.content : match.content
                        result.blocked.append((.unsupportedScheme, label))
                        i = refMatch.endIndex
                        skipDuplicateSpaceAfterRemoval()
                        continue
                    }
                }
            }

            // Markdown link: [label](target) — keep label in prose, emit inert non-clickable chip or blocked notice.
            if !noMoreCloseBracket, !noMoreCloseParen, chars[i] == "[" {
                if let match = parseBracketPair(chars: chars, from: i, noMoreCloseBracket: &noMoreCloseBracket),
                   match.endIndex < n, chars[match.endIndex] == "(",
                   let parenEnd = findMatchingParen(chars: chars, from: match.endIndex, noMoreCloseParen: &noMoreCloseParen) {
                    let target = String(chars[(match.endIndex + 1)..<parenEnd]).trimmingCharacters(in: .whitespacesAndNewlines)
                    let label = match.content
                    let lowerTarget = target.lowercased()
                    let reason = InertMediaPolicy.blockedSchemeReason(for: target)
                    if reason == .scriptOrActiveHtml || reason == .appBridgeUri {
                        result.blocked.append((reason ?? .scriptOrActiveHtml, label.isEmpty ? target : label))
                        i = parenEnd + 1
                        skipDuplicateSpaceAfterRemoval()
                        continue
                    } else if hasDoubleSlashScheme(lowerTarget, scheme: "file") {
                        result.blocked.append((.localFileUri, label.isEmpty ? target : label))
                        i = parenEnd + 1
                        skipDuplicateSpaceAfterRemoval()
                        continue
                    } else {
                        result.cleanText.append(label.isEmpty ? target : label)
                        result.inertLinks.append((label.isEmpty ? target : label, target))
                        i = parenEnd + 1
                        continue
                    }
                }
            }

            // Angle-bracket constructs: autolinks <https://...> or raw active HTML tags <script>...</script>, <img ...>
            // Classify by bounded prefix without copying the span so long `<...>` floods stay strictly O(1) per char.
            if chars[i] == "<",
               let closeAngle = nextCloseAngle(after: i),
               closeAngle - i <= maxAngleTagSpan,
               i + 1 < closeAngle,
               chars[i + 1].isLetter || chars[i + 1] == "/" {
                let precededByIdent = i > 0 && (chars[i - 1].isLetter || chars[i - 1].isNumber || chars[i - 1] == "_")
                let start = i + 1

                if let matchedScheme = matchAngleAutolinkPrefix(chars: chars, at: start, end: closeAngle) {
                    var trimmedEnd = closeAngle
                    while trimmedEnd > start && chars[trimmedEnd - 1].isWhitespace {
                        trimmedEnd -= 1
                    }
                    let inside = String(chars[start..<trimmedEnd])
                    if matchedScheme.isLink {
                        result.cleanText.append(inside)
                        result.inertLinks.append((inside, inside))
                    } else if let reason = matchedScheme.reason {
                        result.blocked.append((reason, inside))
                    }
                    i = closeAngle + 1
                    if !matchedScheme.isLink {
                        skipDuplicateSpaceAfterRemoval()
                    }
                    continue
                }

                // Active HTML tags outside backticks; spare generic type parameters like Promise<Object>.
                if !precededByIdent,
                   let tag = matchAngleActiveHtmlTag(chars: chars, at: start, end: closeAngle) {
                    var nextIdx = closeAngle + 1
                    if !tag.isClosing, pairedHtmlTagNames.contains(tag.name) {
                        if !unmatchedCloseTags.contains(tag.name) {
                            let closeNeedle = Array("</\(tag.name)>")
                            if let closeEnd = findCaseInsensitiveEnd(of: closeNeedle, in: chars, from: nextIdx) {
                                nextIdx = closeEnd
                            } else {
                                unmatchedCloseTags.insert(tag.name)
                                if tag.name == "script" {
                                    // Unclosed <script> suppresses the remainder of the line so JS never leaks.
                                    nextIdx = n
                                }
                            }
                        } else if tag.name == "script" {
                            nextIdx = n
                        }
                    }
                    result.blocked.append((.scriptOrActiveHtml, "<\(tag.name)>"))
                    i = nextIdx
                    skipDuplicateSpaceAfterRemoval()
                    continue
                }
            }

            // O(1) fast-reject bare dangerous URI check (only inspects prefix when char starts a blocked scheme).
            if let uriMatch = matchBareDangerousUri(chars: chars, at: i) {
                result.blocked.append((uriMatch.reason, uriMatch.token))
                i = uriMatch.endIndex
                skipDuplicateSpaceAfterRemoval()
                continue
            }

            result.cleanText.append(chars[i])
            i += 1
        }

        return result
    }

    private static func pairedBlockStarting(_ lowerTrimmed: String) -> (open: String, close: String, label: String)? {
        for entry in pairedBlockOpenTags {
            if lowerTrimmed.hasPrefix(entry.open) {
                let nextIdx = lowerTrimmed.index(lowerTrimmed.startIndex, offsetBy: entry.open.count)
                if nextIdx == lowerTrimmed.endIndex || lowerTrimmed[nextIdx] == ">" || lowerTrimmed[nextIdx] == " " || lowerTrimmed[nextIdx] == "/" {
                    return entry
                }
            }
        }
        return nil
    }

    private static func parseBracketPair(
        chars: [Character],
        from start: Int,
        noMoreCloseBracket: inout Bool
    ) -> (content: String, endIndex: Int)? {
        guard !noMoreCloseBracket, start < chars.count, chars[start] == "[" else { return nil }
        var i = start + 1
        while i < chars.count {
            if chars[i] == "]" {
                return (String(chars[(start + 1)..<i]), i + 1)
            }
            if chars[i] == "[" {
                return nil
            }
            i += 1
        }
        noMoreCloseBracket = true
        return nil
    }

    private static func findMatchingParen(
        chars: [Character],
        from start: Int,
        noMoreCloseParen: inout Bool
    ) -> Int? {
        guard !noMoreCloseParen, start < chars.count, chars[start] == "(" else { return nil }
        var depth = 1
        var i = start + 1
        while i < chars.count {
            if chars[i] == "(" { depth += 1 }
            else if chars[i] == ")" {
                depth -= 1
                if depth == 0 { return i }
            }
            i += 1
        }
        noMoreCloseParen = true
        return nil
    }

    private static func findCaseInsensitiveEnd(
        of lowerNeedle: [Character],
        in chars: [Character],
        from start: Int
    ) -> Int? {
        let m = lowerNeedle.count
        guard m > 0, start + m <= chars.count else { return nil }
        let limit = chars.count - m
        var pos = start
        while pos <= limit {
            if chars[pos] == "<" {
                var matched = true
                for k in 1..<m {
                    if chars[pos + k].lowercased() != String(lowerNeedle[k]) {
                        matched = false
                        break
                    }
                }
                if matched {
                    return pos + m
                }
            }
            pos += 1
        }
        return nil
    }

    private static func asciiLowerByte(_ ch: Character) -> UInt8? {
        let scalars = ch.unicodeScalars
        guard scalars.count == 1, let scalar = scalars.first, scalar.isASCII else { return nil }
        let value = UInt8(scalar.value)
        return value >= 65 && value <= 90 ? value + 32 : value
    }

    private static func isAsciiAlpha(_ byte: UInt8) -> Bool {
        (byte >= 97 && byte <= 122) || (byte >= 65 && byte <= 90)
    }

    private static func isAsciiAlnum(_ byte: UInt8) -> Bool {
        isAsciiAlpha(byte) || (byte >= 48 && byte <= 57)
    }

    private static func matchesAsciiLowerPrefix(
        chars: [Character],
        at start: Int,
        end: Int,
        prefix: [UInt8]
    ) -> Bool {
        guard start + prefix.count <= end else { return false }
        for offset in 0..<prefix.count {
            guard let byte = asciiLowerByte(chars[start + offset]), byte == prefix[offset] else {
                return false
            }
        }
        return true
    }

    private static func matchAngleAutolinkPrefix(
        chars: [Character],
        at start: Int,
        end: Int
    ) -> (reason: InertMediaBlockReason?, isLink: Bool)? {
        guard start < end, let firstByte = asciiLowerByte(chars[start]), isAsciiAlpha(firstByte) else {
            return nil
        }
        var idx = start
        let limit = min(end, start + 16)
        var sawColon = false
        while idx < limit {
            guard let byte = asciiLowerByte(chars[idx]) else { return nil }
            if byte == 58 {
                sawColon = true
                break
            }
            if isAsciiAlnum(byte) || byte == 45 {
                idx += 1
                continue
            }
            return nil
        }
        guard sawColon else { return nil }
        for entry in angleAutolinkPrefixes where matchesAsciiLowerPrefix(chars: chars, at: start, end: end, prefix: entry.prefix) {
            return (entry.reason, entry.isLink)
        }
        return nil
    }

    private static func matchAngleActiveHtmlTag(
        chars: [Character],
        at start: Int,
        end: Int
    ) -> (name: String, isClosing: Bool)? {
        var idx = start
        var isClosing = false
        if idx < end, chars[idx] == "/" {
            isClosing = true
            idx += 1
        }
        guard idx < end, let first = asciiLowerByte(chars[idx]), first >= 97, first <= 122 else {
            return nil
        }
        var nameBytes: [UInt8] = []
        while idx < end && nameBytes.count < 8 {
            guard let byte = asciiLowerByte(chars[idx]), isAsciiAlnum(byte) else { break }
            nameBytes.append(byte)
            idx += 1
        }
        guard !nameBytes.isEmpty, activeHtmlTagNameBytes.contains(nameBytes) else { return nil }
        if idx < end {
            if let byte = asciiLowerByte(chars[idx]), isAsciiAlnum(byte) {
                return nil
            }
            let next = chars[idx]
            guard next.isWhitespace || next == "/" else { return nil }
        }
        return (String(decoding: nameBytes, as: UTF8.self), isClosing)
    }

    private static let bareSchemePrefixes: [(prefix: [Character], reason: InertMediaBlockReason)] = [
        (Array("javascript:"), .scriptOrActiveHtml),
        (Array("vbscript:"), .scriptOrActiveHtml),
        (Array("data:text/html"), .scriptOrActiveHtml),
        (Array("akort-bridge://"), .appBridgeUri),
        (Array("akort://"), .appBridgeUri),
        (Array("file:") + Array("//"), .localFileUri)
    ]

    private static func matchBareDangerousUri(
        chars: [Character],
        at start: Int
    ) -> (reason: InertMediaBlockReason, token: String, endIndex: Int)? {
        let first = chars[start]
        switch first {
        case "j", "J", "v", "V", "d", "D", "a", "A", "f", "F":
            break
        default:
            return nil
        }
        if start > 0 {
            let prev = chars[start - 1]
            if prev.isLetter || prev.isNumber { return nil }
        }
        var matchedReason: InertMediaBlockReason?
        for entry in bareSchemePrefixes {
            let m = entry.prefix.count
            guard start + m <= chars.count else { continue }
            var ok = true
            for k in 0..<m {
                if chars[start + k].lowercased() != String(entry.prefix[k]) {
                    ok = false
                    break
                }
            }
            if ok {
                matchedReason = entry.reason
                break
            }
        }
        guard let reason = matchedReason else { return nil }
        var end = start
        while end < chars.count && !chars[end].isWhitespace {
            end += 1
        }
        let cleaned = String(chars[start..<end]).trimmingCharacters(in: CharacterSet(charactersIn: "<>()\"'.,;"))
        return (reason, cleaned, end)
    }

    private static func hasDoubleSlashScheme(_ lower: String, scheme: String) -> Bool {
        let prefix = "\(scheme):"
        guard lower.hasPrefix(prefix) else { return false }
        return lower.dropFirst(prefix.count).hasPrefix("//")
    }

    private static func classifyDiffLine(_ line: String) -> InertDiffLineKind {
        if line.hasPrefix("@@") {
            return .hunk
        }
        if line.hasPrefix("+") && !line.hasPrefix("+++") {
            return .addition
        }
        if line.hasPrefix("-") && !line.hasPrefix("---") {
            return .deletion
        }
        return .context
    }

    private static func parseHeading(_ trimmed: String) -> (level: Int, text: String)? {
        var hashes = 0
        for ch in trimmed {
            if ch == "#" {
                hashes += 1
            } else {
                break
            }
        }
        guard hashes >= 1, hashes <= 3 else { return nil }
        let rest = trimmed.dropFirst(hashes)
        guard rest.first == " " else { return nil }
        let text = rest.trimmingCharacters(in: .whitespaces)
        guard !text.isEmpty else { return nil }
        return (hashes, text)
    }
}

// CGImage is immutable; @unchecked Sendable avoids SDK-version Sendable conformance drift under Swift 6.
public struct InertDecodedPreviewImage: Equatable, @unchecked Sendable {
    public let width: Int
    public let height: Int
    #if canImport(CoreGraphics)
    public let cgImage: CGImage?
    #endif

    public init(width: Int, height: Int) {
        self.width = width
        self.height = height
        #if canImport(CoreGraphics)
        self.cgImage = nil
        #endif
    }

    #if canImport(CoreGraphics)
    public init(width: Int, height: Int, cgImage: CGImage?) {
        self.width = width
        self.height = height
        self.cgImage = cgImage
    }
    #endif

    public static func == (lhs: InertDecodedPreviewImage, rhs: InertDecodedPreviewImage) -> Bool {
        lhs.width == rhs.width && lhs.height == rhs.height
    }
}

public enum InertArtifactDecodedImage: Equatable, Sendable {
    case validated(InertDecodedPreviewImage)
    case blocked(InertMediaBlockReason)
    case decodeFailed
}

public enum InertArtifactImageDecoder {
    private static let pngSignature: [UInt8] = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]
    private static let jpegSignature: [UInt8] = [0xFF, 0xD8, 0xFF]
    private static let gif87Signature: [UInt8] = [0x47, 0x49, 0x46, 0x38, 0x37, 0x61]
    private static let gif89Signature: [UInt8] = [0x47, 0x49, 0x46, 0x38, 0x39, 0x61]
    private static let riffSignature: [UInt8] = [0x52, 0x49, 0x46, 0x46]
    private static let webpSignature: [UInt8] = [0x57, 0x45, 0x42, 0x50]

    public static func hasAllowlistedImageMagic(_ data: Data) -> Bool {
        let bytes = Array(data.prefix(16))
        if bytes.count >= 8 && Array(bytes[0..<8]) == pngSignature { return true }
        if bytes.count >= 3 && Array(bytes[0..<3]) == jpegSignature { return true }
        if bytes.count >= 6 && (Array(bytes[0..<6]) == gif87Signature || Array(bytes[0..<6]) == gif89Signature) { return true }
        if bytes.count >= 12 && Array(bytes[0..<4]) == riffSignature && Array(bytes[8..<12]) == webpSignature { return true }
        // ISO BMFF / HEIC ftyp box
        if bytes.count >= 12 && bytes[4] == 0x66 && bytes[5] == 0x74 && bytes[6] == 0x79 && bytes[7] == 0x70 {
            let brand = String(bytes: bytes[8..<12], encoding: .ascii)?.lowercased() ?? ""
            if ["heic", "heix", "hevc", "hevx", "mif1", "msf1"].contains(brand) {
                return true
            }
        }
        return false
    }

    public static func parsePngHeaderDimensions(_ data: Data) -> (width: Int, height: Int)? {
        guard data.count >= 24 else { return nil }
        let bytes = Array(data.prefix(24))
        guard Array(bytes[0..<8]) == pngSignature else { return nil }
        // Verify IHDR chunk type at bytes 12..<16
        guard bytes[12] == 0x49, bytes[13] == 0x48, bytes[14] == 0x44, bytes[15] == 0x52 else { return nil }
        let width = (Int(bytes[16]) << 24) | (Int(bytes[17]) << 16) | (Int(bytes[18]) << 8) | Int(bytes[19])
        let height = (Int(bytes[20]) << 24) | (Int(bytes[21]) << 16) | (Int(bytes[22]) << 8) | Int(bytes[23])
        return (width, height)
    }

    public static func inspectAndValidate(data: Data, mediaType: String) -> InertArtifactDecodedImage {
        guard InertMediaPolicy.isSupportedImageMediaType(mediaType) else {
            return .blocked(.unsupportedMediaType)
        }
        guard UInt64(data.count) <= InertMediaPolicy.maxArtifactBytes else {
            return .blocked(.exceedsByteCap)
        }
        // Reject mislabelled payloads (e.g. TIFF/DNG/EXR) before passing bytes into ImageIO.
        guard hasAllowlistedImageMagic(data) else {
            return .blocked(.unsupportedMediaType)
        }
        if let pngDims = parsePngHeaderDimensions(data) {
            if let reason = InertMediaPolicy.validateDecodedImageDimensions(width: pngDims.width, height: pngDims.height) {
                return .blocked(reason)
            }
        }
        #if canImport(ImageIO) && canImport(CoreGraphics)
        let sourceOptions: [CFString: Any] = [kCGImageSourceShouldCache: false]
        guard let source = CGImageSourceCreateWithData(data as CFData, sourceOptions as CFDictionary) else {
            return .decodeFailed
        }
        guard let detectedType = CGImageSourceGetType(source) as String?,
              InertMediaPolicy.allowedImageTypeIdentifiers.contains(detectedType) else {
            return .blocked(.unsupportedMediaType)
        }
        guard let props = CGImageSourceCopyPropertiesAtIndex(source, 0, sourceOptions as CFDictionary) as? [CFString: Any],
              let width = props[kCGImagePropertyPixelWidth] as? Int,
              let height = props[kCGImagePropertyPixelHeight] as? Int else {
            return .decodeFailed
        }
        if let reason = InertMediaPolicy.validateDecodedImageDimensions(width: width, height: height) {
            return .blocked(reason)
        }
        // Downsample off the SwiftUI render pass so full-resolution bitmaps never spike memory in body.
        let thumbOptions: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceShouldCacheImmediately: true,
            kCGImageSourceCreateThumbnailWithTransform: true,
            kCGImageSourceThumbnailMaxPixelSize: InertMediaPolicy.maxThumbnailPixelSize
        ]
        guard let thumbnail = CGImageSourceCreateThumbnailAtIndex(source, 0, thumbOptions as CFDictionary) else {
            return .decodeFailed
        }
        return .validated(InertDecodedPreviewImage(width: width, height: height, cgImage: thumbnail))
        #else
        if let pngDims = parsePngHeaderDimensions(data) {
            return .validated(InertDecodedPreviewImage(width: pngDims.width, height: pngDims.height))
        }
        return .decodeFailed
        #endif
    }
}

@MainActor
public struct InertRichContentView: View {
    public let markdown: String

    @State private var copiedBlockId: String?
    @State private var cachedBlocks: [InertContentBlock] = []

    public init(markdown: String) {
        self.markdown = markdown
        _cachedBlocks = State(initialValue: InertRichMediaParser.cachedParse(markdown))
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            ForEach(cachedBlocks) { block in
                switch block {
                case .heading(_, let level, let text):
                    Text(text)
                        .font(level == 1 ? AkortTypography.navTitle : AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)

                case .paragraph(_, let text):
                    Text(text)
                        .font(AkortTypography.body)
                        .foregroundStyle(AkortColor.body)
                        .textSelection(.enabled)

                case .codeBlock(let id, let language, let code):
                    VStack(alignment: .leading, spacing: 6) {
                        HStack {
                            Text(language ?? String(localized: "chat.media.code_label", table: "Chat"))
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.muted)
                            Spacer()
                            Button {
                                #if canImport(UIKit)
                                UIPasteboard.general.string = code
                                #endif
                                copiedBlockId = id
                            } label: {
                                Text(
                                    copiedBlockId == id
                                        ? String(localized: "chat.common.copied", table: "Chat")
                                        : String(localized: "chat.common.copy", table: "Chat")
                                )
                                .font(AkortTypography.badge)
                                .foregroundStyle(AkortColor.accent)
                                .padding(.horizontal, 8)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                            }
                            .accessibilityIdentifier("chat.code.copy.\(id)")
                        }
                        ScrollView(.horizontal, showsIndicators: true) {
                            Text(code)
                                .font(AkortTypography.mono)
                                .foregroundStyle(AkortColor.ink)
                                .textSelection(.enabled)
                        }
                    }
                    .padding(10)
                    .background(AkortColor.nav, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .stroke(AkortColor.line, lineWidth: 1)
                    )
                    .accessibilityIdentifier("chat.code.block.\(id)")

                case .diffBlock(let id, let lines):
                    VStack(alignment: .leading, spacing: 4) {
                        Text(String(localized: "chat.media.diff_label", table: "Chat"))
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.accent)
                        ScrollView(.horizontal, showsIndicators: true) {
                            VStack(alignment: .leading, spacing: 2) {
                                ForEach(lines) { line in
                                    Text(line.text)
                                        .font(AkortTypography.mono)
                                        .foregroundStyle(diffColor(for: line.kind))
                                }
                            }
                        }
                    }
                    .padding(10)
                    .background(AkortColor.nav, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .stroke(AkortColor.line, lineWidth: 1)
                    )
                    .accessibilityIdentifier("chat.diff.block.\(id)")

                case .inertLink(let id, _, let target):
                    HStack(spacing: 6) {
                        Image(systemName: "link")
                            .font(.system(size: 11, weight: .semibold))
                            .foregroundStyle(AkortColor.muted)
                        Text(
                            String.localizedStringWithFormat(
                                String(localized: "chat.media.inert_link_chip", table: "Chat"),
                                target
                            )
                        )
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                        .lineLimit(1)
                    }
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                    .accessibilityIdentifier("chat.media.inert_link.\(id)")

                case .blockedMedia(let id, let reason, let label):
                    HStack(alignment: .top, spacing: 8) {
                        Image(systemName: "shield.lefthalf.filled")
                            .foregroundStyle(AkortColor.reconnect)
                        Text(reason.localizedDescription(for: label))
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.reconnect)
                    }
                    .padding(10)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 8, style: .continuous)
                            .stroke(AkortColor.reconnect.opacity(0.45), lineWidth: 1)
                    )
                    .accessibilityIdentifier("chat.media.blocked.\(id)")
                }
            }
        }
        .onChange(of: markdown) { _, newValue in
            cachedBlocks = InertRichMediaParser.cachedParse(newValue)
        }
    }

    private func diffColor(for kind: InertDiffLineKind) -> Color {
        switch kind {
        case .hunk: AkortColor.accent
        case .addition: AkortColor.stateRunning
        case .deletion: AkortColor.stateFailed
        case .context: AkortColor.body
        }
    }
}

public enum InertArtifactLoadState: Equatable, Sendable {
    case idle
    case loading
    case loadedText(preview: String, truncated: Bool, isSvgSource: Bool)
    case loadedImage(InertDecodedPreviewImage)
    case blocked(InertMediaBlockReason, detail: String)
    case failed(String)
}

public struct AuthorizedArtifactCardView: View {
    @Bindable public var store: AkortMobileStore
    public let attachment: AttachmentRecord

    @State private var loadState: InertArtifactLoadState = .idle
    @State private var loadGeneration: UInt64 = 0

    public init(store: AkortMobileStore, attachment: AttachmentRecord) {
        self.store = store
        self.attachment = attachment
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 8) {
                Image(systemName: iconName)
                    .foregroundStyle(AkortColor.accent)
                VStack(alignment: .leading, spacing: 2) {
                    Text(attachment.name)
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                        .lineLimit(1)
                    HStack(spacing: 6) {
                        Text(attachment.mediaType)
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.muted)
                        Text(
                            String.localizedStringWithFormat(
                                String(localized: "chat.artifact.bytes_label", table: "Chat"),
                                "\(attachment.byteSize)"
                            )
                        )
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.tertiary)
                        if let width = attachment.width, let height = attachment.height {
                            Text(
                                String.localizedStringWithFormat(
                                    String(localized: "chat.artifact.dimensions_label", table: "Chat"),
                                    "\(width)",
                                    "\(height)"
                                )
                            )
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.tertiary)
                        }
                    }
                }
                Spacer()
                if case .idle = loadState {
                    Button {
                        Task { await loadArtifact() }
                    } label: {
                        Text(String(localized: "chat.artifact.load_action", table: "Chat"))
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.ink)
                            .padding(.horizontal, 10)
                            .frame(minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    }
                    .accessibilityIdentifier("chat.artifact.load.\(attachment.id)")
                }
            }

            if !attachment.sha256.isEmpty {
                Text(
                    String.localizedStringWithFormat(
                        String(localized: "chat.artifact.sha_prefix", table: "Chat"),
                        String(attachment.sha256.prefix(12))
                    )
                )
                .font(AkortTypography.mono)
                .foregroundStyle(AkortColor.tertiary)
            }

            switch loadState {
            case .idle:
                EmptyView()

            case .loading:
                HStack(spacing: 8) {
                    ProgressView()
                        .tint(AkortColor.accent)
                    Text(String(localized: "chat.artifact.loading", table: "Chat"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                }

            case .loadedText(let preview, let truncated, let isSvgSource):
                VStack(alignment: .leading, spacing: 6) {
                    if isSvgSource {
                        Text(String(localized: "chat.artifact.inert_svg_notice", table: "Chat"))
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.reconnect)
                    }
                    ScrollView(.horizontal, showsIndicators: true) {
                        Text(preview.isEmpty ? String(localized: "chat.artifact.empty_preview", table: "Chat") : preview)
                            .font(AkortTypography.mono)
                            .foregroundStyle(AkortColor.ink)
                            .textSelection(.enabled)
                    }
                    if truncated {
                        Text(
                            String.localizedStringWithFormat(
                                String(localized: "chat.artifact.truncated_notice", table: "Chat"),
                                "\(InertMediaPolicy.maxTextPreviewBytes)"
                            )
                        )
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                    }
                }
                .padding(8)
                .background(AkortColor.nav, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .accessibilityIdentifier("chat.artifact.preview.\(attachment.id)")

            case .loadedImage(let decoded):
                VStack(alignment: .leading, spacing: 6) {
                    #if canImport(CoreGraphics)
                    if let cgImage = decoded.cgImage {
                        Image(decorative: cgImage, scale: 1.0)
                            .resizable()
                            .scaledToFit()
                            .frame(maxHeight: 260)
                            .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                            .accessibilityIdentifier("chat.artifact.image.\(attachment.id)")
                    } else {
                        Text(
                            String.localizedStringWithFormat(
                                String(localized: "chat.artifact.dimensions_label", table: "Chat"),
                                "\(decoded.width)",
                                "\(decoded.height)"
                            )
                        )
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                    }
                    #else
                    Text(
                        String.localizedStringWithFormat(
                            String(localized: "chat.artifact.dimensions_label", table: "Chat"),
                            "\(decoded.width)",
                            "\(decoded.height)"
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                    #endif
                }
                .accessibilityIdentifier("chat.artifact.preview.\(attachment.id)")

            case .blocked(let reason, let detail):
                HStack(spacing: 8) {
                    Text(String(localized: "chat.artifact.blocked_badge", table: "Chat"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.reconnect)
                    Text(reason.localizedDescription(for: detail))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.body)
                }
                .padding(8)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                .accessibilityIdentifier("chat.artifact.blocked.\(attachment.id)")

            case .failed(let message):
                HStack(spacing: 8) {
                    Text(
                        String.localizedStringWithFormat(
                            String(localized: "chat.artifact.fetch_failed", table: "Chat"),
                            message
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.danger)
                    Spacer()
                    Button {
                        Task { await loadArtifact() }
                    } label: {
                        Text(String(localized: "chat.common.retry", table: "Chat"))
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.ink)
                            .padding(.horizontal, 10)
                            .frame(minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    }
                }
            }
        }
        .padding(10)
        .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: 10, style: .continuous)
                .stroke(AkortColor.line, lineWidth: 1)
        )
        .accessibilityIdentifier("chat.artifact.card.\(attachment.id)")
        .onChange(of: attachment.sha256) { _, _ in
            loadGeneration &+= 1
            loadState = .idle
        }
    }

    private var iconName: String {
        if InertMediaPolicy.isSupportedImageMediaType(attachment.mediaType) {
            return "photo"
        }
        if InertMediaPolicy.isTextPreviewMediaType(attachment.mediaType) {
            return "doc.text"
        }
        return "paperclip"
    }

    private func loadArtifact() async {
        if let blockReason = InertMediaPolicy.validateAttachment(attachment) {
            loadState = .blocked(blockReason, detail: attachment.mediaType)
            return
        }
        guard let artifactId = attachment.artifactId else {
            loadState = .blocked(.missingIntegrity, detail: attachment.name)
            return
        }

        loadGeneration &+= 1
        let generation = loadGeneration
        let expectedSha = attachment.sha256
        let expectedMediaType = attachment.mediaType
        loadState = .loading
        do {
            let result = try await store.fetchArtifact(
                artifactId: artifactId,
                expectedSha256: InertMediaPolicy.normalizedSha256(expectedSha),
                maxBytes: InertMediaPolicy.maxArtifactBytes
            )
            guard loadGeneration == generation else { return }
            if UInt64(result.bytes.count) > InertMediaPolicy.maxArtifactBytes {
                loadState = .blocked(.exceedsByteCap, detail: attachment.name)
                return
            }

            if InertMediaPolicy.isSupportedImageMediaType(expectedMediaType) {
                let rawBytes = result.bytes
                let decodedOutcome = await Task.detached(priority: .userInitiated) {
                    InertArtifactImageDecoder.inspectAndValidate(data: rawBytes, mediaType: expectedMediaType)
                }.value
                guard loadGeneration == generation else { return }
                switch decodedOutcome {
                case .validated(let decoded):
                    loadState = .loadedImage(decoded)
                case .blocked(let reason):
                    loadState = .blocked(reason, detail: expectedMediaType)
                case .decodeFailed:
                    loadState = .failed(String(localized: "chat.artifact.image_decode_failed", table: "Chat"))
                }
            } else if InertMediaPolicy.isTextPreviewMediaType(expectedMediaType) {
                let truncated = result.bytes.count > InertMediaPolicy.maxTextPreviewBytes
                let slice = truncated ? result.bytes.prefix(InertMediaPolicy.maxTextPreviewBytes) : result.bytes
                let preview = String(decoding: slice, as: UTF8.self)
                loadState = .loadedText(
                    preview: preview,
                    truncated: truncated,
                    isSvgSource: InertMediaPolicy.isSvgMediaType(expectedMediaType)
                )
            } else {
                loadState = .blocked(.unsupportedMediaType, detail: expectedMediaType)
            }
        } catch {
            guard loadGeneration == generation else { return }
            loadState = .failed(error.localizedDescription)
        }
    }
}
