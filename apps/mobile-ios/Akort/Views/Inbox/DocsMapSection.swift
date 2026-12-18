import SwiftUI

private struct DocReaderSelection: Identifiable {
    let id: String
    let docId: String
    let projectId: String
}

internal struct DocsMapSection: View {
    @Bindable var store: AkortMobileStore

    @State private var selectedKind: DocKind? = nil
    @State private var searchQuery: String = ""
    @State private var searchHits: [DocSectionHitRecord] = []
    @State private var hasLoadedDocs = false
    @State private var readerSelection: DocReaderSelection?
    @State private var readerResult: DocReadResultRecord?
    @State private var readerTocOnly: Bool = false

    private static let orderedKinds: [DocKind] = [
        .overview, .domain, .invariant, .decision, .runbook, .external
    ]

    private var activeProjectId: String? {
        if let selectedId = store.selectedMissionId,
           let mission = store.missions.first(where: { $0.id == selectedId }) {
            return mission.project
        }
        return store.missions.first?.project
    }

    private var isDocsUnsupportedOrStale: Bool {
        store.staleCollections.contains("docs") || (store.docsIndex.isEmpty && store.lastBridgeError != nil)
    }

    private var isSearching: Bool {
        !searchQuery.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text(String(localized: "settings.docs.title", table: "Inbox"))
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                if !store.staleDocs.isEmpty {
                    Text(
                        InboxFormat.render(
                            String(localized: "settings.docs.stale_badge", table: "Inbox"),
                            ["count": "\(store.staleDocs.count)"]
                        )
                    )
                    .font(AkortTypography.badge)
                    .foregroundStyle(AkortColor.reconnect)
                    .padding(.horizontal, 8)
                    .padding(.vertical, 3)
                    .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                }
                Button {
                    Task { await reloadDocs() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                        .foregroundStyle(AkortColor.muted)
                        .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                }
                .accessibilityLabel(String(localized: "settings.docs.refresh", table: "Inbox"))
                .accessibilityIdentifier("settings.docs.refresh")
            }

            HStack(spacing: 8) {
                Image(systemName: "magnifyingglass")
                    .foregroundStyle(AkortColor.muted)
                TextField(
                    String(localized: "settings.docs.search_placeholder", table: "Inbox"),
                    text: $searchQuery
                )
                .font(AkortTypography.editable)
                .foregroundStyle(AkortColor.ink)
                .accessibilityIdentifier("settings.docs.search_input")

                if isSearching {
                    Button {
                        searchQuery = ""
                        searchHits = []
                    } label: {
                        Image(systemName: "xmark.circle.fill")
                            .foregroundStyle(AkortColor.muted)
                            .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                    }
                    .accessibilityLabel(String(localized: "settings.docs.clear_search", table: "Inbox"))
                } else {
                    Button {
                        Task { await runSearch() }
                    } label: {
                        Text(String(localized: "settings.docs.search_button", table: "Inbox"))
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.ink)
                            .padding(.horizontal, 10)
                            .frame(minHeight: AkortMetrics.minHitTarget)
                            .background(AkortColor.tray, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                    }
                    .accessibilityIdentifier("settings.docs.search_submit")
                }
            }
            .padding(.horizontal, 12)
            .frame(minHeight: AkortMetrics.minHitTarget)
            .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
            .overlay(
                RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                    .stroke(AkortColor.line, lineWidth: 1)
            )
            .onSubmit {
                Task { await runSearch() }
            }

            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 8) {
                    kindFilterButton(kind: nil, title: String(localized: "settings.docs.kind_all", table: "Inbox"))
                    ForEach(Self.orderedKinds, id: \.rawValue) { kind in
                        kindFilterButton(kind: kind, title: InboxFormat.localizedDocKind(kind))
                    }
                }
            }

            if isSearching {
                if searchHits.isEmpty {
                    Text(String(localized: "settings.docs.no_hits", table: "Inbox"))
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)
                        .padding(14)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                } else {
                    ForEach(Array(searchHits.enumerated()), id: \.offset) { _, hit in
                        Button {
                            openDoc(docId: hit.docId)
                        } label: {
                            VStack(alignment: .leading, spacing: 6) {
                                HStack {
                                    Text(hit.heading)
                                        .font(AkortTypography.sectionTitle)
                                        .foregroundStyle(AkortColor.ink)
                                    Spacer()
                                    Text(
                                        InboxFormat.render(
                                            String(localized: "settings.docs.tokens_est", table: "Inbox"),
                                            ["tokens": "\(hit.tokenEstimate)"]
                                        )
                                    )
                                    .font(AkortTypography.metadata)
                                    .foregroundStyle(AkortColor.tertiary)
                                }
                                Text(hit.relPath)
                                    .font(AkortTypography.mono)
                                    .foregroundStyle(AkortColor.accent)
                                Text(hit.snippet)
                                    .font(AkortTypography.body)
                                    .foregroundStyle(AkortColor.body)
                            }
                            .padding(12)
                            .frame(maxWidth: .infinity, alignment: .leading)
                            .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                            .overlay(
                                RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                                    .stroke(AkortColor.cardEdge, lineWidth: 1)
                            )
                        }
                        .buttonStyle(.plain)
                        .accessibilityIdentifier("settings.docs.hit.\(hit.docId)")
                    }
                }
            } else if store.docsIndex.isEmpty {
                Text(
                    isDocsUnsupportedOrStale
                        ? String(localized: "settings.docs.unsupported", table: "Inbox")
                        : String(localized: "settings.docs.empty", table: "Inbox")
                )
                .font(AkortTypography.metadata)
                .foregroundStyle(AkortColor.muted)
                .padding(14)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                .accessibilityIdentifier("settings.docs.empty")
            } else {
                ForEach(store.docsIndex) { doc in
                    Button {
                        openDoc(docId: doc.id)
                    } label: {
                        VStack(alignment: .leading, spacing: 6) {
                            HStack(spacing: 6) {
                                Text(doc.title)
                                    .font(AkortTypography.sectionTitle)
                                    .foregroundStyle(AkortColor.ink)
                                Spacer()
                                Text(InboxFormat.localizedDocKind(doc.kind))
                                    .font(AkortTypography.badge)
                                    .foregroundStyle(AkortColor.accent)
                                if doc.stale {
                                    Text(String(localized: "settings.docs.stale_pill", table: "Inbox"))
                                        .font(AkortTypography.badge)
                                        .foregroundStyle(AkortColor.reconnect)
                                        .padding(.horizontal, 6)
                                        .padding(.vertical, 2)
                                        .background(AkortColor.warn, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
                                }
                            }

                            Text(doc.summary)
                                .font(AkortTypography.body)
                                .foregroundStyle(AkortColor.body)

                            HStack {
                                Text(doc.relPath.isEmpty ? doc.id : doc.relPath)
                                    .font(AkortTypography.mono)
                                    .foregroundStyle(AkortColor.tertiary)
                                Spacer()
                                Text(
                                    InboxFormat.render(
                                        String(localized: "settings.docs.tokens_est", table: "Inbox"),
                                        ["tokens": "\(doc.tokenEstimate)"]
                                    )
                                )
                                .font(AkortTypography.metadata)
                                .foregroundStyle(AkortColor.muted)
                            }

                            if doc.stale, !doc.staleFiles.isEmpty {
                                Text(
                                    InboxFormat.render(
                                        String(localized: "settings.docs.stale_files", table: "Inbox"),
                                        ["files": doc.staleFiles.joined(separator: ", ")]
                                    )
                                )
                                .font(AkortTypography.mono)
                                .foregroundStyle(AkortColor.reconnect)
                            }
                        }
                        .padding(14)
                        .frame(maxWidth: .infinity, alignment: .leading)
                        .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                        .overlay(
                            RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                                .stroke(doc.stale ? AkortColor.reconnect : AkortColor.cardEdge, lineWidth: 1)
                        )
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("settings.docs.item.\(doc.id)")
                }
            }
        }
        .accessibilityIdentifier("settings.docs.section")
        .task {
            guard !hasLoadedDocs else { return }
            hasLoadedDocs = true
            await reloadDocs()
        }
        .sheet(item: $readerSelection) { selection in
            ScrollView {
                VStack(alignment: .leading, spacing: 12) {
                    HStack {
                        Text(readerResult?.meta.title ?? selection.docId)
                            .font(AkortTypography.navTitle)
                            .foregroundStyle(AkortColor.ink)
                        Spacer()
                        Button("common.cancel") {
                            readerSelection = nil
                            readerResult = nil
                        }
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.muted)
                        .frame(minHeight: AkortMetrics.minHitTarget)
                    }

                    Picker(String(localized: "settings.docs.reader_mode", table: "Inbox"), selection: $readerTocOnly) {
                        Text(String(localized: "settings.docs.reader_body", table: "Inbox")).tag(false)
                        Text(String(localized: "settings.docs.reader_toc", table: "Inbox")).tag(true)
                    }
                    .pickerStyle(.segmented)
                    .onChange(of: readerTocOnly) { _, nextTocOnly in
                        Task {
                            readerResult = await store.readDoc(
                                projectId: selection.projectId,
                                docId: selection.docId,
                                tocOnly: nextTocOnly
                            )
                        }
                    }

                    if let result = readerResult {
                        switch result.content {
                        case .body(let markdown):
                            Text(markdown)
                                .font(AkortTypography.body)
                                .foregroundStyle(AkortColor.body)
                        case .toc(let entries):
                            ForEach(Array(entries.enumerated()), id: \.offset) { _, entry in
                                HStack {
                                    Text(entry.heading)
                                        .font(AkortTypography.body)
                                        .foregroundStyle(AkortColor.ink)
                                        .padding(.leading, CGFloat(max(0, Int(entry.level) - 1)) * 12)
                                    Spacer()
                                    Text(
                                        InboxFormat.render(
                                            String(localized: "settings.docs.tokens_est", table: "Inbox"),
                                            ["tokens": "\(entry.tokenEstimate)"]
                                        )
                                    )
                                    .font(AkortTypography.metadata)
                                    .foregroundStyle(AkortColor.tertiary)
                                }
                                .padding(.vertical, 4)
                            }
                        }
                    } else {
                        Text(String(localized: "settings.docs.loading", table: "Inbox"))
                            .font(AkortTypography.metadata)
                            .foregroundStyle(AkortColor.muted)
                    }
                }
                .padding(AkortMetrics.sideGutter)
            }
            .background(AkortColor.palette)
            .presentationDetents([.medium, .large])
            .task(id: selection.id) {
                readerResult = await store.readDoc(
                    projectId: selection.projectId,
                    docId: selection.docId,
                    tocOnly: readerTocOnly
                )
            }
        }
    }

    private func kindFilterButton(kind: DocKind?, title: String) -> some View {
        Button {
            selectedKind = kind
            Task {
                await reloadDocs()
                if isSearching {
                    await runSearch()
                }
            }
        } label: {
            Text(title)
                .font(AkortTypography.badge)
                .foregroundStyle(selectedKind == kind ? AkortColor.ink : AkortColor.muted)
                .padding(.horizontal, 12)
                .frame(minHeight: AkortMetrics.minHitTarget)
                .background(
                    selectedKind == kind ? AkortColor.raised : AkortColor.panel,
                    in: RoundedRectangle(cornerRadius: 10, style: .continuous)
                )
        }
        .accessibilityIdentifier("settings.docs.kind.\(kind?.rawValue ?? "all")")
    }

    private func reloadDocs() async {
        guard let projectId = activeProjectId else { return }
        await store.refreshDocs(projectId: projectId, kind: selectedKind)
        await store.refreshStaleDocs(projectId: projectId)
    }

    private func runSearch() async {
        let trimmed = searchQuery.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty, let projectId = activeProjectId else {
            searchHits = []
            return
        }
        searchHits = await store.searchDocs(projectId: projectId, query: trimmed, kind: selectedKind)
    }

    private func openDoc(docId: String) {
        guard let projectId = activeProjectId else { return }
        readerTocOnly = false
        readerResult = nil
        readerSelection = DocReaderSelection(id: "\(projectId):\(docId)", docId: docId, projectId: projectId)
    }
}
