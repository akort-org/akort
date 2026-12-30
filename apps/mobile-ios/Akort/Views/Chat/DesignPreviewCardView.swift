import Foundation
import SwiftUI
#if canImport(CoreGraphics)
import CoreGraphics
#endif

public struct DesignPreviewCardView: View {
    @Bindable public var store: AkortMobileStore
    public let gate: DesignGateRecord

    @State private var isReviseComposerOpen: Bool = false
    @State private var isWaiveComposerOpen: Bool = false
    @State private var isSubmitting: Bool = false
    @State private var decisionError: String?
    @State private var previewState: InertArtifactLoadState = .idle
    @State private var previewGeneration: UInt64 = 0

    public init(store: AkortMobileStore, gate: DesignGateRecord) {
        self.store = store
        self.gate = gate
    }

    private var canMutate: Bool {
        gate.canDecide && !store.isEnvironmentDisconnected && !isSubmitting
    }

    private var canApproveOrRevise: Bool {
        canMutate && gate.artifact != nil
    }

    private var artifactIdentity: String {
        guard let artifact = gate.artifact else { return "none" }
        return "\(artifact.id)|\(artifact.revision)|\(artifact.contentDigest)"
    }

    public var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack(spacing: 8) {
                Image(systemName: "rectangle.and.pencil.and.ellipsis")
                    .foregroundStyle(AkortColor.accent)
                Text(String(localized: "chat.design.title", table: "Chat"))
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                Text(stateLabel(for: gate.state))
                    .font(AkortTypography.badge)
                    .foregroundStyle(stateColor(for: gate.state))
                    .padding(.horizontal, 8)
                    .padding(.vertical, 4)
                    .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .accessibilityIdentifier("design.preview.state.\(gate.nodeId)")
            }

            if let artifact = gate.artifact {
                VStack(alignment: .leading, spacing: 6) {
                    Text(
                        String.localizedStringWithFormat(
                            String(localized: "chat.design.metadata_line", table: "Chat"),
                            artifact.planId,
                            "\(artifact.revision)"
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)

                    sourceView(for: artifact.source)

                    HStack(spacing: 8) {
                        Text(
                            String.localizedStringWithFormat(
                                String(localized: "chat.design.digest_label", table: "Chat"),
                                artifact.contentDigest
                            )
                        )
                        .font(AkortTypography.mono)
                        .foregroundStyle(AkortColor.tertiary)
                        .lineLimit(1)

                        if let structuralRev = gate.nodeStructuralRevision {
                            Spacer()
                            Text(
                                String.localizedStringWithFormat(
                                    String(localized: "chat.design.structural_rev", table: "Chat"),
                                    "\(structuralRev)"
                                )
                            )
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.tertiary)
                        }
                    }

                    if case .path(let path) = artifact.source {
                        designPreviewBody(artifact: artifact, path: path)
                    }
                }
            } else {
                Text(String(localized: "chat.design.no_artifact", table: "Chat"))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
            }

            if let decidedBy = gate.decidedBy, !decidedBy.isEmpty {
                VStack(alignment: .leading, spacing: 2) {
                    Text(
                        String.localizedStringWithFormat(
                            String(localized: "chat.design.decided_by", table: "Chat"),
                            decidedBy
                        )
                    )
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.muted)

                    if let reason = gate.reason, !reason.isEmpty {
                        Text(reason)
                            .font(AkortTypography.body)
                            .foregroundStyle(AkortColor.body)
                    }
                }
                .padding(8)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(AkortColor.nav, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            }

            if let decisionError, !decisionError.isEmpty {
                Text(
                    String.localizedStringWithFormat(
                        String(localized: "chat.design.action.failed", table: "Chat"),
                        decisionError
                    )
                )
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.danger)
            }

            if !gate.canDecide {
                Text(String(localized: "chat.design.cannot_decide", table: "Chat"))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.reconnect)
            } else if store.isEnvironmentDisconnected {
                Text(String(localized: "chat.common.offline_action_disabled", table: "Chat"))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.reconnect)
            }

            HStack(spacing: 8) {
                Button {
                    Task { await approve() }
                } label: {
                    let isPrimary = gate.state == .pending && !isReviseComposerOpen && !isWaiveComposerOpen
                    Text(String(localized: "chat.design.action.approve", table: "Chat"))
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(isPrimary && canApproveOrRevise ? AkortColor.onPrimary : AkortColor.ink)
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(
                            isPrimary && canApproveOrRevise ? AkortColor.primary : AkortColor.tray,
                            in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                        )
                }
                .disabled(!canApproveOrRevise)
                .accessibilityIdentifier("design.preview.approve.\(gate.nodeId)")

                Button {
                    isWaiveComposerOpen = false
                    isReviseComposerOpen.toggle()
                } label: {
                    Text(String(localized: "chat.design.action.revise", table: "Chat"))
                        .font(AkortTypography.sectionTitle)
                        .foregroundStyle(AkortColor.ink)
                        .padding(.horizontal, 12)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                }
                .disabled(!canApproveOrRevise)
                .accessibilityIdentifier("design.preview.revise.\(gate.nodeId)")

                Button {
                    isReviseComposerOpen = false
                    isWaiveComposerOpen.toggle()
                } label: {
                    Text(String(localized: "chat.design.action.waive", table: "Chat"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                        .padding(.horizontal, 10)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                        .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                }
                .disabled(!canMutate)
                .accessibilityIdentifier("design.preview.waive.\(gate.nodeId)")

                Spacer()

                Button {
                    Task { await store.refreshDesignGate(nodeId: gate.nodeId) }
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .foregroundStyle(AkortColor.muted)
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }
                .accessibilityLabel(String(localized: "chat.design.action.refresh", table: "Chat"))
                .accessibilityIdentifier("design.preview.refresh.\(gate.nodeId)")
            }

            if isReviseComposerOpen {
                let feedback = store.composerDraft(DraftKeys.reviseFeedback(gate.nodeId))
                VStack(alignment: .leading, spacing: 8) {
                    TextField(
                        String(localized: "chat.design.feedback_placeholder", table: "Chat"),
                        text: store.draftBinding(feedback.token),
                        axis: .vertical
                    )
                    .font(AkortTypography.editable)
                    .foregroundStyle(AkortColor.ink)
                    .lineLimit(2...4)
                    .padding(10)
                    .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .stroke(AkortColor.inputEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("design.preview.feedback.input")

                    HStack(spacing: 8) {
                        Button {
                            Task { await submitRevision(feedback.token) }
                        } label: {
                            Text(String(localized: "chat.design.action.submit_revision", table: "Chat"))
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.onPrimary)
                                .padding(.horizontal, 12)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                                .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        }
                        .disabled(!canApproveOrRevise || feedback.isBlank)
                        .accessibilityIdentifier("design.preview.feedback.submit")

                        Button("common.cancel") {
                            isReviseComposerOpen = false
                        }
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                    }
                }
            }

            if isWaiveComposerOpen {
                let reason = store.composerDraft(DraftKeys.waiveReason(gate.nodeId))
                VStack(alignment: .leading, spacing: 8) {
                    TextField(
                        String(localized: "chat.design.waive_placeholder", table: "Chat"),
                        text: store.draftBinding(reason.token),
                        axis: .vertical
                    )
                    .font(AkortTypography.editable)
                    .foregroundStyle(AkortColor.ink)
                    .lineLimit(2...4)
                    .padding(10)
                    .background(AkortColor.composer, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: 10, style: .continuous)
                            .stroke(AkortColor.inputEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("design.preview.waive.input")

                    HStack(spacing: 8) {
                        Button {
                            Task { await submitWaive(reason.token) }
                        } label: {
                            Text(String(localized: "chat.design.action.submit_waive", table: "Chat"))
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.onPrimary)
                                .padding(.horizontal, 12)
                                .frame(minHeight: AkortMetrics.minHitTarget)
                                .background(AkortColor.primary, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
                        }
                        .disabled(!canMutate || reason.isBlank)
                        .accessibilityIdentifier("design.preview.waive.submit")

                        Button("common.cancel") {
                            isWaiveComposerOpen = false
                        }
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                    }
                }
            }
        }
        .padding(12)
        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
        .overlay(
            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                .stroke(AkortColor.cardEdge, lineWidth: 1)
        )
        .accessibilityIdentifier("design.preview.card.\(gate.nodeId)")
        // Reset cached preview and invalidate any in-flight fetch whenever the gate's artifact changes.
        .onChange(of: artifactIdentity) { _, _ in
            previewGeneration &+= 1
            previewState = .idle
            decisionError = nil
        }
    }

    @ViewBuilder
    private func sourceView(for source: DesignArtifactSource) -> some View {
        switch source {
        case .path(let path):
            Text(
                String.localizedStringWithFormat(
                    String(localized: "chat.design.source_path", table: "Chat"),
                    path
                )
            )
            .font(AkortTypography.mono)
            .foregroundStyle(AkortColor.ink)
            .lineLimit(2)

        case .externalRef(let ref):
            // Default-deny network: external refs are displayed strictly as inert text and never fetched.
            HStack(alignment: .top, spacing: 6) {
                Image(systemName: "shield.lefthalf.filled")
                    .foregroundStyle(AkortColor.reconnect)
                Text(
                    String.localizedStringWithFormat(
                        String(localized: "chat.design.external_ref_inert", table: "Chat"),
                        ref
                    )
                )
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.reconnect)
            }
            .padding(8)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 8, style: .continuous))

        case .unknown:
            Text(String(localized: "chat.design.source_unknown", table: "Chat"))
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.muted)
        }
    }

    @ViewBuilder
    private func designPreviewBody(artifact: DesignArtifactRecord, path: String) -> some View {
        switch previewState {
        case .idle:
            Button {
                Task { await loadDesignPreview(artifact: artifact, path: path) }
            } label: {
                HStack(spacing: 6) {
                    Image(systemName: "photo")
                    Text(String(localized: "chat.design.action.preview", table: "Chat"))
                }
                .font(AkortTypography.badge)
                .foregroundStyle(AkortColor.accent)
                .padding(.horizontal, 10)
                .frame(minHeight: AkortMetrics.minHitTarget)
                .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            }
            .accessibilityIdentifier("design.preview.load.\(gate.nodeId)")

        case .loading:
            HStack(spacing: 8) {
                ProgressView()
                    .tint(AkortColor.accent)
                Text(String(localized: "chat.artifact.loading", table: "Chat"))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
            }

        case .loadedImage(let decoded):
            #if canImport(CoreGraphics)
            if let cgImage = decoded.cgImage {
                Image(decorative: cgImage, scale: 1.0)
                    .resizable()
                    .scaledToFit()
                    .frame(maxHeight: 240)
                    .clipShape(RoundedRectangle(cornerRadius: 8, style: .continuous))
                    .accessibilityIdentifier("design.preview.image.\(gate.nodeId)")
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

        case .loadedText(let preview, _, let isSvgSource):
            VStack(alignment: .leading, spacing: 4) {
                if isSvgSource {
                    Text(String(localized: "chat.artifact.inert_svg_notice", table: "Chat"))
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.reconnect)
                }
                ScrollView(.horizontal, showsIndicators: true) {
                    Text(preview)
                        .font(AkortTypography.mono)
                        .foregroundStyle(AkortColor.ink)
                }
            }
            .padding(8)
            .background(AkortColor.nav, in: RoundedRectangle(cornerRadius: 8, style: .continuous))

        case .blocked(let reason, let detail):
            Text(reason.localizedDescription(for: detail))
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.reconnect)

        case .failed(let message):
            Text(
                String.localizedStringWithFormat(
                    String(localized: "chat.design.preview_unavailable", table: "Chat"),
                    message
                )
            )
            .font(AkortTypography.metadata)
            .foregroundStyle(AkortColor.muted)
        }
    }

    private func loadDesignPreview(artifact: DesignArtifactRecord, path: String) async {
        previewGeneration &+= 1
        let generation = previewGeneration
        let inferredMediaType = Self.inferredMediaType(for: path)
        let digest = InertMediaPolicy.normalizedSha256(artifact.contentDigest)
        guard !artifact.id.isEmpty, !digest.isEmpty else {
            previewState = .blocked(.missingIntegrity, detail: artifact.id)
            return
        }

        previewState = .loading
        do {
            let result = try await store.fetchArtifact(
                artifactId: artifact.id,
                expectedSha256: digest,
                maxBytes: InertMediaPolicy.maxArtifactBytes
            )
            guard previewGeneration == generation else { return }
            if UInt64(result.bytes.count) > InertMediaPolicy.maxArtifactBytes {
                previewState = .blocked(.exceedsByteCap, detail: artifact.id)
                return
            }
            if InertMediaPolicy.isSupportedImageMediaType(inferredMediaType) {
                let rawBytes = result.bytes
                let decodedOutcome = await Task.detached(priority: .userInitiated) {
                    InertArtifactImageDecoder.inspectAndValidate(data: rawBytes, mediaType: inferredMediaType)
                }.value
                guard previewGeneration == generation else { return }
                switch decodedOutcome {
                case .validated(let decoded):
                    previewState = .loadedImage(decoded)
                case .blocked(let reason):
                    previewState = .blocked(reason, detail: inferredMediaType)
                case .decodeFailed:
                    previewState = .failed(String(localized: "chat.artifact.image_decode_failed", table: "Chat"))
                }
            } else if InertMediaPolicy.isTextPreviewMediaType(inferredMediaType) {
                let truncated = result.bytes.count > InertMediaPolicy.maxTextPreviewBytes
                let slice = truncated ? result.bytes.prefix(InertMediaPolicy.maxTextPreviewBytes) : result.bytes
                previewState = .loadedText(
                    preview: String(decoding: slice, as: UTF8.self),
                    truncated: truncated,
                    isSvgSource: InertMediaPolicy.isSvgMediaType(inferredMediaType)
                )
            } else {
                previewState = .blocked(.unsupportedMediaType, detail: inferredMediaType)
            }
        } catch {
            guard previewGeneration == generation else { return }
            previewState = .failed(error.localizedDescription)
        }
    }

    private func approve() async {
        guard let structuralRev = gate.nodeStructuralRevision,
              let artifact = gate.artifact else { return }
        isSubmitting = true
        decisionError = nil
        defer { isSubmitting = false }
        await store.approveDesign(
            nodeId: gate.nodeId,
            reviewedStructuralRevision: structuralRev,
            artifactRevision: artifact.revision,
            contentDigest: artifact.contentDigest
        )
        await reconcileDecisionOutcome()
    }

    private func submitRevision(_ feedback: DraftToken) async {
        guard let structuralRev = gate.nodeStructuralRevision,
              let artifact = gate.artifact else { return }
        let nodeId = gate.nodeId
        isSubmitting = true
        decisionError = nil
        defer { isSubmitting = false }
        let isAccepted = await store.submitDrafts([feedback]) { [store] texts in
            await store.reviseDesign(
                nodeId: nodeId,
                reviewedStructuralRevision: structuralRev,
                artifactRevision: artifact.revision,
                feedback: texts[0]
            )
        }.value
        await reconcileDecisionOutcome()
        if isAccepted { isReviseComposerOpen = false }
    }

    private func submitWaive(_ reason: DraftToken) async {
        guard let structuralRev = gate.nodeStructuralRevision else { return }
        let nodeId = gate.nodeId
        isSubmitting = true
        decisionError = nil
        defer { isSubmitting = false }
        let isAccepted = await store.submitDrafts([reason]) { [store] texts in
            await store.waiveDesignGate(
                nodeId: nodeId,
                reviewedStructuralRevision: structuralRev,
                reason: texts[0]
            )
        }.value
        await reconcileDecisionOutcome()
        if isAccepted { isWaiveComposerOpen = false }
    }

    private func reconcileDecisionOutcome() async {
        if let err = store.lastBridgeError, !err.isEmpty {
            decisionError = err
            await store.refreshDesignGate(nodeId: gate.nodeId)
        }
    }

    private func stateLabel(for state: DesignGateState) -> String {
        switch state {
        case .pending: String(localized: "chat.design.state.pending", table: "Chat")
        case .approved: String(localized: "chat.design.state.approved", table: "Chat")
        case .revise: String(localized: "chat.design.state.revise", table: "Chat")
        case .waived: String(localized: "chat.design.state.waived", table: "Chat")
        }
    }

    private func stateColor(for state: DesignGateState) -> Color {
        switch state {
        case .pending: AkortColor.stateNeedsYou
        case .approved: AkortColor.stateRunning
        case .revise: AkortColor.reconnect
        case .waived: AkortColor.muted
        }
    }

    public static func inferredMediaType(for path: String) -> String {
        let lower = path.lowercased()
        if lower.hasSuffix(".png") { return "image/png" }
        if lower.hasSuffix(".jpg") || lower.hasSuffix(".jpeg") { return "image/jpeg" }
        if lower.hasSuffix(".webp") { return "image/webp" }
        if lower.hasSuffix(".heic") { return "image/heic" }
        if lower.hasSuffix(".gif") { return "image/gif" }
        if lower.hasSuffix(".svg") { return "image/svg+xml" }
        if lower.hasSuffix(".json") { return "application/json" }
        if lower.hasSuffix(".xml") { return "application/xml" }
        let textExtensions = [".txt", ".md", ".log", ".css", ".html", ".swift", ".rs", ".ts", ".js", ".yml", ".yaml", ".toml"]
        if textExtensions.contains(where: { lower.hasSuffix($0) }) {
            return "text/plain"
        }
        return "application/octet-stream"
    }
}
