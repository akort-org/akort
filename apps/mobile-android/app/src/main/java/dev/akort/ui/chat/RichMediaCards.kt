package dev.akort.ui.chat

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.detectTransformGestures
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Remove
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Shield
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableFloatStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.platform.testTag
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import dev.akort.R
import dev.akort.bridge.ArtifactBytesResult
import dev.akort.bridge.AttachmentRecord
import dev.akort.bridge.CacheImpact
import dev.akort.bridge.ContextPolicy
import dev.akort.bridge.HandoffNoticeRecord
import dev.akort.bridge.HandoffReason
import dev.akort.bridge.RouteTargetRecord
import dev.akort.bridge.sha256Hex
import dev.akort.theme.AkortColors
import dev.akort.theme.AkortDimens
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlin.math.roundToInt

@Composable
fun TranscriptRichBody(
    body: String,
    modifier: Modifier = Modifier,
    onFileLineClick: ((FileLineRef) -> Unit)? = null
) {
    val blocks = remember(body) { InertMediaGuard.parseTranscriptBlocks(body) }
    val refs = remember(body) { InertMediaGuard.extractFileLineRefs(body) }
    Column(modifier = modifier, verticalArrangement = Arrangement.spacedBy(8.dp)) {
        if (blocks.isEmpty() && body.isNotBlank()) {
            Text(text = body, style = MaterialTheme.typography.bodyMedium, color = AkortColors.Body)
        }
        blocks.forEach { block ->
            when (block) {
                is TranscriptBlock.Heading -> Text(
                    text = block.text,
                    style = when (block.level) {
                        1, 2 -> MaterialTheme.typography.titleLarge
                        3 -> MaterialTheme.typography.titleMedium
                        else -> MaterialTheme.typography.bodyLarge
                    },
                    fontWeight = FontWeight.SemiBold,
                    color = AkortColors.Ink
                )
                is TranscriptBlock.Paragraph -> Text(
                    text = block.text,
                    style = MaterialTheme.typography.bodyMedium,
                    color = AkortColors.Body
                )
                is TranscriptBlock.CodeBlock -> {
                    if (block.language != null) {
                        Text(
                            text = "${stringResource(R.string.media_code_header)} · ${block.language}",
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                    } else {
                        Text(
                            text = stringResource(R.string.media_code_header),
                            style = MaterialTheme.typography.labelMedium,
                            color = AkortColors.Muted
                        )
                    }
                    Surface(
                        modifier = Modifier.fillMaxWidth(),
                        shape = RoundedCornerShape(12.dp),
                        color = AkortColors.Raised,
                        border = BorderStroke(1.dp, AkortColors.Line)
                    ) {
                        Text(
                            text = block.code,
                            style = MaterialTheme.typography.labelSmall,
                            fontFamily = FontFamily.Monospace,
                            color = AkortColors.Body,
                            modifier = Modifier.padding(12.dp)
                        )
                    }
                }
                is TranscriptBlock.DiffBlock -> {
                    Text(
                        text = stringResource(R.string.media_diff_header),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                    Surface(
                        modifier = Modifier.fillMaxWidth(),
                        shape = RoundedCornerShape(12.dp),
                        color = AkortColors.Raised,
                        border = BorderStroke(1.dp, AkortColors.Line)
                    ) {
                        Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            block.lines.forEach { line ->
                                val color = when {
                                    line.startsWith("+") -> AkortColors.StateRunning
                                    line.startsWith("-") -> AkortColors.Danger
                                    line.startsWith("@@") -> AkortColors.Accent
                                    else -> AkortColors.Body
                                }
                                Text(
                                    text = line,
                                    style = MaterialTheme.typography.labelSmall,
                                    fontFamily = FontFamily.Monospace,
                                    color = color
                                )
                            }
                        }
                    }
                }
                is TranscriptBlock.BulletList -> Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    block.items.forEach { item ->
                        Row(verticalAlignment = Alignment.Top) {
                            Text("•", style = MaterialTheme.typography.bodyMedium, color = AkortColors.Tertiary)
                            Spacer(Modifier.width(8.dp))
                            Text(item, style = MaterialTheme.typography.bodyMedium, color = AkortColors.Body)
                        }
                    }
                }
                is TranscriptBlock.TableBlock -> Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        block.headers.forEach { header ->
                            Text(
                                text = header,
                                style = MaterialTheme.typography.labelMedium,
                                color = AkortColors.Ink,
                                fontWeight = FontWeight.SemiBold,
                                modifier = Modifier.weight(1f)
                            )
                        }
                    }
                    block.rows.forEach { row ->
                        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            row.forEach { cell ->
                                Text(
                                    text = cell,
                                    style = MaterialTheme.typography.labelMedium,
                                    color = AkortColors.Body,
                                    modifier = Modifier.weight(1f)
                                )
                            }
                        }
                    }
                }
            }
        }
        if (refs.isNotEmpty()) {
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                refs.take(4).forEach { ref ->
                    val chipText = stringResource(R.string.media_file_line_chip, ref.path, ref.line)
                    Surface(
                        modifier = if (onFileLineClick != null) {
                            Modifier
                                .clickable { onFileLineClick(ref) }
                                .testTag("media.fileline.${ref.path}:${ref.line}")
                        } else {
                            Modifier
                        },
                        shape = RoundedCornerShape(8.dp),
                        color = AkortColors.Tray
                    ) {
                        Text(
                            text = chipText,
                            style = MaterialTheme.typography.labelSmall,
                            fontFamily = FontFamily.Monospace,
                            color = AkortColors.Accent,
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                            modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp)
                        )
                    }
                }
            }
        }
    }
}

private sealed interface AttachmentLoadState {
    data object Idle : AttachmentLoadState
    data object Loading : AttachmentLoadState
    data class LoadedImage(val decoded: DecodedInertImage) : AttachmentLoadState
    data class LoadedText(val text: String) : AttachmentLoadState
    data class LoadedHtml(val sanitized: String) : AttachmentLoadState
    data class Failed(val reason: MediaBlockReason) : AttachmentLoadState
}

@Composable
fun InertAttachmentList(
    attachments: List<AttachmentRecord>,
    isOffline: Boolean,
    onFetchArtifact: (suspend (artifactId: String, expectedSha256: String, maxBytes: Long) -> Result<ArtifactBytesResult>)?,
    modifier: Modifier = Modifier
) {
    if (attachments.isEmpty()) return
    Column(modifier = modifier, verticalArrangement = Arrangement.spacedBy(10.dp)) {
        attachments.forEach { attachment ->
            InertAttachmentCard(
                attachment = attachment,
                isOffline = isOffline,
                onFetchArtifact = onFetchArtifact
            )
        }
    }
}

@Composable
private fun InertAttachmentCard(
    attachment: AttachmentRecord,
    isOffline: Boolean,
    onFetchArtifact: (suspend (artifactId: String, expectedSha256: String, maxBytes: Long) -> Result<ArtifactBytesResult>)?
) {
    val validation = remember(attachment) { InertMediaGuard.validateAttachment(attachment) }
    var loadState by remember(attachment.id) { mutableStateOf<AttachmentLoadState>(AttachmentLoadState.Idle) }
    var expanded by remember(attachment.id) { mutableStateOf(false) }
    var lightboxOpen by remember(attachment.id) { mutableStateOf(false) }
    val scope = rememberCoroutineScope()

    val blockedReason: MediaBlockReason? = when {
        validation is AttachmentValidationResult.Blocked -> validation.reason
        isOffline -> MediaBlockReason.OfflineUnavailable
        else -> null
    }

    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .testTag("media.card.${attachment.id}"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, AkortColors.CardEdge)
    ) {
        Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                Icon(
                    imageVector = Icons.Outlined.Shield,
                    contentDescription = null,
                    tint = AkortColors.Accent,
                    modifier = Modifier.width(18.dp)
                )
                Column(modifier = Modifier.weight(1f)) {
                    Text(
                        text = attachment.name,
                        style = MaterialTheme.typography.titleMedium,
                        color = AkortColors.Ink,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis
                    )
                    Text(
                        text = "${attachment.mediaType} · ${InertMediaGuard.formatByteSize(attachment.byteSize)}",
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Tertiary
                    )
                }
                Text(
                    text = stringResource(R.string.media_inert_badge),
                    style = MaterialTheme.typography.labelSmall,
                    color = AkortColors.Accent,
                    modifier = Modifier
                        .background(AkortColors.Tray, RoundedCornerShape(8.dp))
                        .padding(horizontal = 8.dp, vertical = 4.dp)
                )
            }

            if (attachment.sha256.isNotBlank()) {
                Text(
                    text = "sha256:${attachment.sha256.take(16)}",
                    style = MaterialTheme.typography.labelSmall,
                    fontFamily = FontFamily.Monospace,
                    color = AkortColors.Tertiary,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis
                )
            }

            if (blockedReason != null) {
                Text(
                    text = blockedReasonLabel(blockedReason),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Danger,
                    modifier = Modifier.testTag("media.blocked.${attachment.id}")
                )
                return@Column
            }

            when (val state = loadState) {
                is AttachmentLoadState.Idle -> {
                    Button(
                        onClick = {
                            val artifactId = attachment.artifactId
                            val fetcher = onFetchArtifact
                            val maxBytes = when (validation) {
                                is AttachmentValidationResult.AllowedImage -> validation.effectiveMaxBytes
                                is AttachmentValidationResult.AllowedTextPreview -> validation.effectiveMaxBytes
                                is AttachmentValidationResult.InertHtmlSandboxed -> validation.effectiveMaxBytes
                                is AttachmentValidationResult.Blocked -> 0L
                            }
                            if (artifactId.isNullOrBlank() || fetcher == null) {
                                loadState = AttachmentLoadState.Failed(MediaBlockReason.MissingArtifactId)
                                return@Button
                            }
                            loadState = AttachmentLoadState.Loading
                            scope.launch {
                                val result = try {
                                    fetcher(artifactId, attachment.sha256, maxBytes)
                                } catch (cancelled: CancellationException) {
                                    throw cancelled
                                } catch (error: Throwable) {
                                    Result.failure(error)
                                }
                                loadState = withContext(Dispatchers.Default) {
                                    result.fold(
                                        onSuccess = { artifact ->
                                            when (validation) {
                                                is AttachmentValidationResult.AllowedImage ->
                                                    InertMediaGuard.decodeInertImageBitmap(artifact, attachment.sha256, maxBytes)
                                                        .fold(
                                                            onSuccess = { AttachmentLoadState.LoadedImage(it) },
                                                            onFailure = { AttachmentLoadState.Failed(mapLoadFailure(it)) }
                                                        )
                                                is AttachmentValidationResult.AllowedTextPreview ->
                                                    decodeTextPayload(artifact, attachment.sha256, maxBytes)
                                                        ?.let { AttachmentLoadState.LoadedText(it) }
                                                        ?: AttachmentLoadState.Failed(MediaBlockReason.DigestMismatch)
                                                is AttachmentValidationResult.InertHtmlSandboxed ->
                                                    decodeTextPayload(artifact, attachment.sha256, maxBytes)
                                                        ?.let { AttachmentLoadState.LoadedHtml(InertMediaGuard.sanitizeInertHtmlToPlainText(it)) }
                                                        ?: AttachmentLoadState.Failed(MediaBlockReason.DigestMismatch)
                                                is AttachmentValidationResult.Blocked -> AttachmentLoadState.Failed(validation.reason)
                                            }
                                        },
                                        onFailure = { error -> AttachmentLoadState.Failed(mapLoadFailure(error)) }
                                    )
                                }
                            }
                        },
                        enabled = onFetchArtifact != null,
                        modifier = Modifier
                            .heightIn(min = AkortDimens.MinTarget)
                            .testTag("media.load.${attachment.id}"),
                        colors = ButtonDefaults.buttonColors(
                            containerColor = AkortColors.Primary,
                            contentColor = AkortColors.OnPrimary
                        ),
                        shape = RoundedCornerShape(12.dp)
                    ) {
                        Text(stringResource(R.string.media_load_preview))
                    }
                }
                is AttachmentLoadState.Loading -> {
                    Text(
                        text = stringResource(R.string.media_loading),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                }
                is AttachmentLoadState.Failed -> {
                    Text(
                        text = blockedReasonLabel(state.reason),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Danger
                    )
                    OutlinedButton(
                        onClick = { loadState = AttachmentLoadState.Idle },
                        modifier = Modifier.heightIn(min = AkortDimens.MinTarget),
                        shape = RoundedCornerShape(12.dp)
                    ) {
                        Text(stringResource(R.string.media_retry))
                    }
                }
                is AttachmentLoadState.LoadedImage -> {
                    Box(
                        modifier = Modifier
                            .fillMaxWidth()
                            .heightIn(min = 160.dp, max = 320.dp)
                            .background(AkortColors.Bg, RoundedCornerShape(12.dp))
                            .clickable { lightboxOpen = true }
                            .testTag("media.image.${attachment.id}"),
                        contentAlignment = Alignment.Center
                    ) {
                        Image(
                            bitmap = state.decoded.bitmap,
                            contentDescription = attachment.name,
                            contentScale = ContentScale.Fit,
                            modifier = Modifier.fillMaxWidth()
                        )
                    }
                    Text(
                        text = "${state.decoded.decodedWidth}×${state.decoded.decodedHeight} · ${InertMediaGuard.formatByteSize(state.decoded.totalBytes)}",
                        style = MaterialTheme.typography.labelSmall,
                        color = AkortColors.Tertiary
                    )
                    if (lightboxOpen) {
                        ImageLightbox(
                            decoded = state.decoded,
                            name = attachment.name,
                            onDismiss = { lightboxOpen = false }
                        )
                    }
                }
                is AttachmentLoadState.LoadedText -> {
                    Surface(
                        modifier = Modifier.fillMaxWidth(),
                        shape = RoundedCornerShape(12.dp),
                        color = AkortColors.Raised,
                        border = BorderStroke(1.dp, AkortColors.Line)
                    ) {
                        Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                            Box(
                                modifier = if (expanded) {
                                    Modifier
                                        .fillMaxWidth()
                                        .heightIn(max = 280.dp)
                                        .verticalScroll(rememberScrollState())
                                } else {
                                    Modifier.fillMaxWidth()
                                }
                            ) {
                                Text(
                                    text = if (expanded) state.text else state.text.take(1200),
                                    style = MaterialTheme.typography.labelSmall,
                                    fontFamily = FontFamily.Monospace,
                                    color = AkortColors.Body
                                )
                            }
                            if (state.text.length > 1200) {
                                TextButton(
                                    onClick = { expanded = !expanded },
                                    modifier = Modifier.heightIn(min = AkortDimens.MinTarget)
                                ) {
                                    Text(
                                        text = stringResource(if (expanded) R.string.media_collapse else R.string.media_expand_preview),
                                        color = AkortColors.Accent
                                    )
                                }
                            }
                        }
                    }
                }
                is AttachmentLoadState.LoadedHtml -> {
                    Text(
                        text = stringResource(R.string.media_html_inert_notice),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                    Surface(
                        modifier = Modifier.fillMaxWidth(),
                        shape = RoundedCornerShape(12.dp),
                        color = AkortColors.Raised,
                        border = BorderStroke(1.dp, AkortColors.Line)
                    ) {
                        Box(
                            modifier = if (expanded) {
                                Modifier
                                    .fillMaxWidth()
                                    .heightIn(max = 280.dp)
                                    .verticalScroll(rememberScrollState())
                                    .padding(12.dp)
                            } else {
                                Modifier
                                    .fillMaxWidth()
                                    .padding(12.dp)
                            }
                        ) {
                            Text(
                                text = if (expanded) state.sanitized else state.sanitized.take(1200),
                                style = MaterialTheme.typography.bodyMedium,
                                color = AkortColors.Body
                            )
                        }
                    }
                    if (state.sanitized.length > 1200) {
                        TextButton(
                            onClick = { expanded = !expanded },
                            modifier = Modifier.heightIn(min = AkortDimens.MinTarget)
                        ) {
                            Text(
                                text = stringResource(if (expanded) R.string.media_collapse else R.string.media_expand_preview),
                                color = AkortColors.Accent
                            )
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun ImageLightbox(
    decoded: DecodedInertImage,
    name: String,
    onDismiss: () -> Unit
) {
    var zoom by remember { mutableFloatStateOf(1f) }
    val minZoom = InertMediaGuard.MIN_LIGHTBOX_ZOOM
    val maxZoom = InertMediaGuard.MAX_LIGHTBOX_ZOOM
    val zoomPercent = (zoom * 100f).roundToInt()

    Dialog(
        onDismissRequest = onDismiss,
        properties = DialogProperties(usePlatformDefaultWidth = false)
    ) {
        Surface(
            modifier = Modifier
                .fillMaxSize()
                .testTag("media.lightbox"),
            color = AkortColors.Bg
        ) {
            Column(modifier = Modifier.fillMaxSize()) {
                Row(
                    modifier = Modifier
                        .fillMaxWidth()
                        .background(AkortColors.Nav)
                        .padding(horizontal = 8.dp, vertical = 8.dp),
                    verticalAlignment = Alignment.CenterVertically
                ) {
                    Text(
                        text = name,
                        style = MaterialTheme.typography.titleMedium,
                        color = AkortColors.Ink,
                        maxLines = 1,
                        overflow = TextOverflow.Ellipsis,
                        modifier = Modifier
                            .weight(1f)
                            .padding(horizontal = 8.dp)
                    )
                    IconButton(
                        onClick = { zoom = (zoom / 1.25f).coerceIn(minZoom, maxZoom) },
                        modifier = Modifier.heightIn(min = AkortDimens.MinTarget)
                    ) {
                        Icon(Icons.Outlined.Remove, contentDescription = stringResource(R.string.media_zoom_out), tint = AkortColors.Ink)
                    }
                    Text(
                        text = stringResource(R.string.media_zoom_percent, zoomPercent),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Muted
                    )
                    IconButton(
                        onClick = { zoom = (zoom * 1.25f).coerceIn(minZoom, maxZoom) },
                        modifier = Modifier.heightIn(min = AkortDimens.MinTarget)
                    ) {
                        Icon(Icons.Outlined.Add, contentDescription = stringResource(R.string.media_zoom_in), tint = AkortColors.Ink)
                    }
                    IconButton(
                        onClick = { zoom = 1f },
                        modifier = Modifier.heightIn(min = AkortDimens.MinTarget)
                    ) {
                        Icon(Icons.Outlined.Refresh, contentDescription = stringResource(R.string.media_zoom_reset), tint = AkortColors.Muted)
                    }
                    IconButton(
                        onClick = onDismiss,
                        modifier = Modifier.heightIn(min = AkortDimens.MinTarget)
                    ) {
                        Icon(Icons.Outlined.Close, contentDescription = stringResource(R.string.media_close_lightbox), tint = AkortColors.Ink)
                    }
                }
                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .pointerInput(minZoom, maxZoom) {
                            detectTransformGestures { _, _, gestureZoom, _ ->
                                zoom = (zoom * gestureZoom).coerceIn(minZoom, maxZoom)
                            }
                        },
                    contentAlignment = Alignment.Center
                ) {
                    Image(
                        bitmap = decoded.bitmap,
                        contentDescription = name,
                        contentScale = ContentScale.Fit,
                        modifier = Modifier
                            .fillMaxSize()
                            .graphicsLayer {
                                scaleX = zoom
                                scaleY = zoom
                            }
                    )
                }
            }
        }
    }
}

@Composable
fun HandoffNoticeCard(
    handoff: HandoffNoticeRecord,
    compact: Boolean = false,
    onInspectArtifact: ((String) -> Unit)? = null,
    modifier: Modifier = Modifier
) {
    Surface(
        modifier = modifier
            .fillMaxWidth()
            .testTag("handoff.card.${handoff.pinGeneration}"),
        shape = RoundedCornerShape(AkortDimens.CardRadius),
        color = AkortColors.Panel,
        border = BorderStroke(1.dp, AkortColors.Reconnect.copy(alpha = 0.45f))
    ) {
        Column(modifier = Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
            Row(
                modifier = Modifier.fillMaxWidth(),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp)
            ) {
                Text(
                    text = stringResource(R.string.handoff_title),
                    style = MaterialTheme.typography.titleMedium,
                    color = AkortColors.Ink,
                    modifier = Modifier.weight(1f)
                )
                if (compact) {
                    Text(
                        text = stringResource(R.string.handoff_compact_badge),
                        style = MaterialTheme.typography.labelSmall,
                        color = AkortColors.Accent,
                        modifier = Modifier
                            .background(AkortColors.Tray, RoundedCornerShape(8.dp))
                            .padding(horizontal = 8.dp, vertical = 4.dp)
                    )
                }
            }
            Text(
                text = stringResource(
                    R.string.handoff_route_format,
                    formatRoute(handoff.fromRoute),
                    formatRoute(handoff.toRoute)
                ),
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Body
            )
            Row(
                modifier = Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(8.dp),
                verticalAlignment = Alignment.CenterVertically
            ) {
                Surface(
                    modifier = Modifier.testTag("handoff.reason.${handoff.reason.wireName}"),
                    shape = RoundedCornerShape(8.dp),
                    color = AkortColors.Tray
                ) {
                    Text(
                        text = handoffReasonLabel(handoff.reason),
                        style = MaterialTheme.typography.labelMedium,
                        color = AkortColors.Reconnect,
                        modifier = Modifier.padding(horizontal = 8.dp, vertical = 4.dp)
                    )
                }
                Text(
                    text = stringResource(R.string.handoff_pin_generation, handoff.pinGeneration),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }
            Text(
                text = stringResource(R.string.handoff_accounts_format, handoff.fromAccountKey, handoff.toAccountKey),
                style = MaterialTheme.typography.labelMedium,
                color = AkortColors.Muted
            )
            if (compact) return@Column
            handoff.cacheImpact?.let { cache ->
                Text(
                    text = stringResource(R.string.handoff_cache_label, cacheImpactLabel(cache)),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }
            handoff.contextPolicy?.let { policy ->
                Text(
                    text = stringResource(R.string.handoff_context_label, contextPolicyLabel(policy)),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Muted
                )
            }
            handoff.summaryStats?.let { stats ->
                Text(
                    text = stringResource(
                        R.string.handoff_stats_format,
                        stats.turnsCompacted,
                        stats.tokensBefore,
                        stats.tokensAfter,
                        stats.filesTouched
                    ),
                    style = MaterialTheme.typography.labelMedium,
                    color = AkortColors.Body
                )
            }
            handoff.artifactId?.let { artifactId ->
                TextButton(
                    onClick = { onInspectArtifact?.invoke(artifactId) },
                    enabled = onInspectArtifact != null,
                    modifier = Modifier.heightIn(min = AkortDimens.MinTarget)
                ) {
                    Text(
                        text = stringResource(R.string.handoff_artifact_ref, artifactId),
                        color = AkortColors.Accent
                    )
                }
            }
        }
    }
}

private fun formatRoute(route: RouteTargetRecord): String {
    val effort = route.effortKey?.takeIf { it.isNotBlank() }?.let { " ($it)" }.orEmpty()
    return "${route.environmentId} · ${route.harnessKey}/${route.modelKey} [${route.poolKey}]$effort"
}

@Composable
internal fun handoffReasonLabel(reason: HandoffReason): String = when (reason) {
    HandoffReason.Manual -> stringResource(R.string.handoff_reason_manual)
    HandoffReason.Quota -> stringResource(R.string.handoff_reason_quota)
    HandoffReason.Outage -> stringResource(R.string.handoff_reason_outage)
    HandoffReason.Failback -> stringResource(R.string.handoff_reason_failback)
}

@Composable
internal fun cacheImpactLabel(cache: CacheImpact): String = when (cache) {
    CacheImpact.Warm -> stringResource(R.string.handoff_cache_warm)
    CacheImpact.Partial -> stringResource(R.string.handoff_cache_partial)
    CacheImpact.Cold -> stringResource(R.string.handoff_cache_cold)
}

@Composable
internal fun contextPolicyLabel(policy: ContextPolicy): String = when (policy) {
    ContextPolicy.Keep -> stringResource(R.string.handoff_context_keep)
    ContextPolicy.Compact -> stringResource(R.string.handoff_context_compact)
    ContextPolicy.Fresh -> stringResource(R.string.handoff_context_fresh)
}

@Composable
internal fun blockedReasonLabel(reason: MediaBlockReason): String = when (reason) {
    MediaBlockReason.MissingArtifactId -> stringResource(R.string.media_blocked_missing_id)
    MediaBlockReason.MissingDigest -> stringResource(R.string.media_blocked_missing_digest)
    MediaBlockReason.UnsupportedMediaType -> stringResource(R.string.media_blocked_unsupported_type)
    MediaBlockReason.ExceedsByteCap -> stringResource(R.string.media_blocked_byte_cap)
    MediaBlockReason.ExceedsPixelCap -> stringResource(R.string.media_blocked_pixel_cap)
    MediaBlockReason.DigestMismatch -> stringResource(R.string.media_blocked_digest_mismatch)
    MediaBlockReason.ForbiddenUriScheme -> stringResource(R.string.media_blocked_forbidden_uri)
    MediaBlockReason.DecodeFailed -> stringResource(R.string.media_blocked_decode_failed)
    MediaBlockReason.OfflineUnavailable -> stringResource(R.string.media_blocked_offline)
}

private fun decodeTextPayload(
    result: ArtifactBytesResult,
    expectedSha256: String,
    maxBytes: Long
): String? {
    if (result.totalBytes > maxBytes || result.bytes.size.toLong() > maxBytes) return null
    if (!result.sha256.equals(expectedSha256, ignoreCase = true)) return null
    val digest = runCatching { sha256Hex(result.bytes) }.getOrNull() ?: return null
    if (!digest.equals(expectedSha256, ignoreCase = true)) return null
    return result.bytes.toString(Charsets.UTF_8)
}

private fun mapLoadFailure(error: Throwable): MediaBlockReason {
    val message = error.message.orEmpty()
    return when {
        message.contains("digest", ignoreCase = true) -> MediaBlockReason.DigestMismatch
        message.contains("pixel", ignoreCase = true) -> MediaBlockReason.ExceedsPixelCap
        message.contains("byte", ignoreCase = true) || message.contains("cap", ignoreCase = true) -> MediaBlockReason.ExceedsByteCap
        message.contains("offline", ignoreCase = true) -> MediaBlockReason.OfflineUnavailable
        else -> MediaBlockReason.DecodeFailed
    }
}
