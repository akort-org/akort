package dev.akort.ui.chat

import android.graphics.Bitmap
import android.graphics.BitmapFactory
import androidx.compose.ui.graphics.ImageBitmap
import androidx.compose.ui.graphics.asImageBitmap
import dev.akort.bridge.ArtifactBytesResult
import dev.akort.bridge.AttachmentRecord
import dev.akort.bridge.MAX_MOBILE_ARTIFACT_BYTES
import dev.akort.bridge.sha256Hex
import java.util.Locale

data class MediaAccessPolicy(
    val scriptExecutionAllowed: Boolean = false,
    val networkAccessAllowed: Boolean = false,
    val fileUriAccessAllowed: Boolean = false,
    val appBridgeAccessAllowed: Boolean = false
)

enum class MediaBlockReason {
    MissingArtifactId,
    MissingDigest,
    UnsupportedMediaType,
    ExceedsByteCap,
    ExceedsPixelCap,
    DigestMismatch,
    ForbiddenUriScheme,
    DecodeFailed,
    OfflineUnavailable
}

sealed interface AttachmentValidationResult {
    data class AllowedImage(val effectiveMaxBytes: Long) : AttachmentValidationResult
    data class AllowedTextPreview(val effectiveMaxBytes: Long) : AttachmentValidationResult
    data class InertHtmlSandboxed(val effectiveMaxBytes: Long) : AttachmentValidationResult
    data class Blocked(val reason: MediaBlockReason) : AttachmentValidationResult
}

data class DecodedInertImage(
    val bitmap: ImageBitmap,
    val originalWidth: Int,
    val originalHeight: Int,
    val decodedWidth: Int,
    val decodedHeight: Int,
    val totalBytes: Long,
    val sha256: String
)

sealed interface TranscriptBlock {
    data class Heading(val level: Int, val text: String) : TranscriptBlock
    data class Paragraph(val text: String) : TranscriptBlock
    data class CodeBlock(val language: String?, val code: String) : TranscriptBlock
    data class DiffBlock(val lines: List<String>) : TranscriptBlock
    data class BulletList(val items: List<String>) : TranscriptBlock
    data class TableBlock(val headers: List<String>, val rows: List<List<String>>) : TranscriptBlock
}

data class FileLineRef(val path: String, val line: Int)

object InertMediaGuard {
    const val MAX_INLINE_IMAGE_BYTES: Long = 8L * 1024L * 1024L
    const val MAX_TEXT_PREVIEW_BYTES: Long = 128L * 1024L
    const val MAX_IMAGE_DIMENSION_PX: Int = 4096
    const val MAX_IMAGE_TOTAL_PIXELS: Long = 16_777_216L
    const val MIN_LIGHTBOX_ZOOM: Float = 0.25f
    const val MAX_LIGHTBOX_ZOOM: Float = 8.0f

    val INERT_DEFAULT_POLICY: MediaAccessPolicy = MediaAccessPolicy()

    private val IMAGE_MEDIA_TYPES = setOf("image/png", "image/jpeg", "image/webp")
    private val HTML_MEDIA_TYPES = setOf("text/html", "application/xhtml+xml", "image/svg+xml")
    private val TEXT_MEDIA_TYPES = setOf("text/plain", "text/markdown", "text/x-diff", "text/csv", "application/json")

    fun validateAttachment(
        attachment: AttachmentRecord,
        policy: MediaAccessPolicy = INERT_DEFAULT_POLICY
    ): AttachmentValidationResult {
        val policyIsInert = !policy.scriptExecutionAllowed &&
            !policy.networkAccessAllowed &&
            !policy.fileUriAccessAllowed &&
            !policy.appBridgeAccessAllowed
        if (!policyIsInert) return AttachmentValidationResult.Blocked(MediaBlockReason.ForbiddenUriScheme)
        if (attachment.artifactId.isNullOrBlank()) return AttachmentValidationResult.Blocked(MediaBlockReason.MissingArtifactId)
        if (attachment.sha256.isBlank()) return AttachmentValidationResult.Blocked(MediaBlockReason.MissingDigest)

        val normalizedType = attachment.mediaType.substringBefore(';').trim().lowercase(Locale.US)
        val imageCap = minOf(MAX_INLINE_IMAGE_BYTES, MAX_MOBILE_ARTIFACT_BYTES)
        return when {
            normalizedType in IMAGE_MEDIA_TYPES -> {
                if (attachment.byteSize !in 1L..imageCap) {
                    AttachmentValidationResult.Blocked(MediaBlockReason.ExceedsByteCap)
                } else {
                    val width = attachment.width
                    val height = attachment.height
                    if (width != null || height != null) {
                        if (width == null || height == null || width <= 0 || height <= 0 || !validateDecodedImageBounds(width, height)) {
                            AttachmentValidationResult.Blocked(MediaBlockReason.ExceedsPixelCap)
                        } else {
                            AttachmentValidationResult.AllowedImage(imageCap)
                        }
                    } else {
                        AttachmentValidationResult.AllowedImage(imageCap)
                    }
                }
            }
            normalizedType in HTML_MEDIA_TYPES -> {
                if (attachment.byteSize !in 1L..MAX_TEXT_PREVIEW_BYTES) {
                    AttachmentValidationResult.Blocked(MediaBlockReason.ExceedsByteCap)
                } else {
                    AttachmentValidationResult.InertHtmlSandboxed(MAX_TEXT_PREVIEW_BYTES)
                }
            }
            normalizedType in TEXT_MEDIA_TYPES -> {
                if (attachment.byteSize !in 1L..MAX_TEXT_PREVIEW_BYTES) {
                    AttachmentValidationResult.Blocked(MediaBlockReason.ExceedsByteCap)
                } else {
                    AttachmentValidationResult.AllowedTextPreview(MAX_TEXT_PREVIEW_BYTES)
                }
            }
            else -> AttachmentValidationResult.Blocked(MediaBlockReason.UnsupportedMediaType)
        }
    }

    fun validateDecodedImageBounds(width: Int, height: Int): Boolean {
        if (width <= 0 || height <= 0) return false
        if (width > MAX_IMAGE_DIMENSION_PX || height > MAX_IMAGE_DIMENSION_PX) return false
        return width.toLong() * height.toLong() <= MAX_IMAGE_TOTAL_PIXELS
    }

    fun computeInSampleSize(rawWidth: Int, rawHeight: Int, targetMaxDim: Int = 1024): Int {
        if (rawWidth <= 0 || rawHeight <= 0) return 1
        val target = targetMaxDim.coerceAtLeast(1)
        var sampleSize = 1
        while (maxOf(rawWidth, rawHeight) / sampleSize > target) {
            sampleSize *= 2
        }
        return sampleSize
    }

    fun decodeInertImageBitmap(
        result: ArtifactBytesResult,
        expectedSha256: String,
        maxBytes: Long = MAX_INLINE_IMAGE_BYTES
    ): Result<DecodedInertImage> {
        if (expectedSha256.isBlank()) return Result.failure(IllegalArgumentException("Missing expected SHA-256 digest"))
        if (maxBytes <= 0L || maxBytes > MAX_MOBILE_ARTIFACT_BYTES) {
            return Result.failure(IllegalArgumentException("maxBytes must be in 1..$MAX_MOBILE_ARTIFACT_BYTES"))
        }
        val effectiveMaxBytes = minOf(maxBytes, MAX_INLINE_IMAGE_BYTES)
        if (result.totalBytes > effectiveMaxBytes || result.bytes.isEmpty()) {
            return Result.failure(IllegalArgumentException("Artifact exceeds byte cap"))
        }
        if (result.bytes.size.toLong() > effectiveMaxBytes) {
            return Result.failure(IllegalArgumentException("Artifact bytes exceed byte cap"))
        }
        if (!result.sha256.equals(expectedSha256, ignoreCase = true)) {
            return Result.failure(IllegalStateException("Artifact digest mismatch"))
        }
        val computedDigest = runCatching { sha256Hex(result.bytes) }.getOrElse {
            return Result.failure(IllegalStateException("Failed to hash artifact bytes"))
        }
        if (!computedDigest.equals(expectedSha256, ignoreCase = true)) {
            return Result.failure(IllegalStateException("Artifact digest mismatch"))
        }

        val bounds = BitmapFactory.Options().apply { inJustDecodeBounds = true }
        try {
            BitmapFactory.decodeByteArray(result.bytes, 0, result.bytes.size, bounds)
        } catch (error: Throwable) {
            return Result.failure(IllegalStateException("Failed to inspect image bounds", error))
        }
        val originalWidth = bounds.outWidth
        val originalHeight = bounds.outHeight
        if (originalWidth <= 0 || originalHeight <= 0) {
            return Result.failure(IllegalStateException("Image bounds invalid"))
        }
        if (!validateDecodedImageBounds(originalWidth, originalHeight)) {
            return Result.failure(IllegalStateException("Image exceeds pixel cap"))
        }

        val sampleSize = computeInSampleSize(originalWidth, originalHeight)
        val decodeOptions = BitmapFactory.Options().apply {
            inSampleSize = sampleSize
            inPreferredConfig = Bitmap.Config.ARGB_8888
        }
        val bitmap: Bitmap = try {
            BitmapFactory.decodeByteArray(result.bytes, 0, result.bytes.size, decodeOptions)
                ?: return Result.failure(IllegalStateException("Image decode returned null"))
        } catch (error: Throwable) {
            return Result.failure(IllegalStateException("Failed to decode image", error))
        }
        if (bitmap.width <= 0 || bitmap.height <= 0) {
            return Result.failure(IllegalStateException("Decoded image dimensions invalid"))
        }
        return Result.success(
            DecodedInertImage(
                bitmap = bitmap.asImageBitmap(),
                originalWidth = originalWidth,
                originalHeight = originalHeight,
                decodedWidth = bitmap.width,
                decodedHeight = bitmap.height,
                totalBytes = result.bytes.size.toLong(),
                sha256 = computedDigest
            )
        )
    }

    fun sanitizeInertHtmlToPlainText(rawHtml: String): String {
        var text = rawHtml
        text = text.replace(Regex("(?is)<(script|style|iframe|object|embed|svg)\\b[^>]*>.*?</\\1\\s*>"), " ")
        text = text.replace(Regex("(?i)\\son[a-z]+\\s*=\\s*(\"[^\"]*\"|'[^']*'|[^\\s>]+)"), " ")
        text = text.replace(Regex("(?i)\\b(?:javascript|file|data)\\s*:[^\\s\"'<>]*"), " ")
        text = text.replace(Regex("(?s)<[^>]+>"), " ")
        text = text
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#39;", "'")
        return text.replace(Regex("\\s+"), " ").trim()
    }

    fun isSafeExternalUri(uri: String): Boolean {
        val trimmed = uri.trim()
        if (trimmed.isEmpty()) return false
        val scheme = trimmed.substringBefore(':', missingDelimiterValue = "").lowercase(Locale.US)
        return when (scheme) {
            "", "http", "https", "file", "content", "javascript", "data", "intent", "blob", "about" -> false
            else -> false
        }
    }

    fun formatByteSize(bytes: Long): String {
        if (bytes < 1024L) return "$bytes B"
        val units = arrayOf("KB", "MB", "GB", "TB")
        var value = bytes.toDouble()
        var unitIndex = -1
        while (value >= 1024.0 && unitIndex < units.lastIndex) {
            value /= 1024.0
            unitIndex += 1
        }
        return String.format(Locale.US, "%.1f %s", value, units[unitIndex])
    }

    private val TABLE_SEPARATOR = Regex("^\\s*\\|?\\s*:?-{2,}:?\\s*(\\|\\s*:?-{2,}:?\\s*)+\\|?\\s*$")
    private val FILE_LINE_PATTERN = Regex("""(?<![A-Za-z0-9_])([A-Za-z0-9_./-]+\.[A-Za-z0-9]+):(\d+)(?::\d+)?(?![A-Za-z0-9_])""")

    fun parseTranscriptBlocks(body: String): List<TranscriptBlock> {
        if (body.isBlank()) return emptyList()
        val lines = body.replace("\r\n", "\n").replace('\r', '\n').split('\n')
        val blocks = mutableListOf<TranscriptBlock>()
        var index = 0
        while (index < lines.size) {
            val line = lines[index]
            val trimmed = line.trim()
            if (trimmed.isEmpty()) {
                index += 1
                continue
            }
            if (trimmed.startsWith("```")) {
                val language = trimmed.removePrefix("```").trim().ifBlank { null }
                val codeLines = mutableListOf<String>()
                index += 1
                while (index < lines.size && !lines[index].trim().startsWith("```")) {
                    codeLines.add(lines[index])
                    index += 1
                }
                if (index < lines.size) index += 1
                if (language != null && (language.equals("diff", ignoreCase = true) || language.equals("patch", ignoreCase = true))) {
                    blocks.add(TranscriptBlock.DiffBlock(codeLines))
                } else {
                    blocks.add(TranscriptBlock.CodeBlock(language, codeLines.joinToString("\n")))
                }
                continue
            }
            if (trimmed.startsWith("diff --git ")) {
                val diffLines = mutableListOf<String>()
                while (index < lines.size && (lines[index].trim().startsWith("diff --git ") || lines[index].startsWith("+") || lines[index].startsWith("-") || lines[index].startsWith("@@") || lines[index].startsWith("index ") || lines[index].startsWith("--- ") || lines[index].startsWith("+++ "))) {
                    diffLines.add(lines[index])
                    index += 1
                }
                blocks.add(TranscriptBlock.DiffBlock(diffLines))
                continue
            }
            if (trimmed.startsWith("#")) {
                val match = Regex("^(#{1,6})\\s+(.+)$").find(trimmed)
                if (match != null) {
                    blocks.add(TranscriptBlock.Heading(match.groupValues[1].length, match.groupValues[2].trim()))
                    index += 1
                    continue
                }
            }
            if (trimmed.contains('|') && index + 1 < lines.size && TABLE_SEPARATOR.matches(lines[index + 1])) {
                val headers = parseTableRow(lines[index])
                index += 2
                val rows = mutableListOf<List<String>>()
                while (index < lines.size && lines[index].trim().contains('|')) {
                    rows.add(parseTableRow(lines[index]))
                    index += 1
                }
                blocks.add(TranscriptBlock.TableBlock(headers, rows))
                continue
            }
            if (isBulletLine(trimmed)) {
                val items = mutableListOf<String>()
                while (index < lines.size && isBulletLine(lines[index].trim())) {
                    items.add(lines[index].trim().substring(2).trim())
                    index += 1
                }
                blocks.add(TranscriptBlock.BulletList(items))
                continue
            }
            val paragraphLines = mutableListOf<String>()
            while (index < lines.size) {
                val current = lines[index]
                val currentTrimmed = current.trim()
                if (currentTrimmed.isEmpty()) break
                if (paragraphLines.isNotEmpty() && isBlockStart(lines, index)) break
                paragraphLines.add(currentTrimmed)
                index += 1
            }
            if (paragraphLines.isNotEmpty()) {
                blocks.add(TranscriptBlock.Paragraph(paragraphLines.joinToString(" ")))
            } else {
                index += 1
            }
        }
        return blocks
    }

    fun extractFileLineRefs(text: String): List<FileLineRef> {
        if (text.isBlank()) return emptyList()
        val refs = mutableListOf<FileLineRef>()
        FILE_LINE_PATTERN.findAll(text).forEach { match ->
            val path = match.groupValues[1]
            val line = match.groupValues[2].toIntOrNull()
            if (line != null && line > 0 && !path.contains("://")) {
                refs.add(FileLineRef(path, line))
            }
        }
        return refs.distinct()
    }

    private fun isBulletLine(trimmed: String): Boolean =
        (trimmed.startsWith("- ") || trimmed.startsWith("* ") || trimmed.startsWith("+ ")) && trimmed.length > 2

    private fun isBlockStart(lines: List<String>, index: Int): Boolean {
        val trimmed = lines[index].trim()
        if (trimmed.startsWith("```")) return true
        if (trimmed.startsWith("diff --git ")) return true
        if (Regex("^#{1,6}\\s+.+$").matches(trimmed)) return true
        if (isBulletLine(trimmed)) return true
        if (trimmed.contains('|') && index + 1 < lines.size && TABLE_SEPARATOR.matches(lines[index + 1])) return true
        return false
    }

    private fun parseTableRow(line: String): List<String> {
        return line.trim().trim('|').split('|').map { it.trim() }
    }
}
