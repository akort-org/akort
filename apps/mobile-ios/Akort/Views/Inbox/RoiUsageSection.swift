import SwiftUI

internal struct RoiUsageSection: View {
    @Bindable var store: AkortMobileStore

    private var orderedSummaries: [MissionRoiSummaryRecord] {
        store.missionRoiSummaries.values.sorted { $0.missionId < $1.missionId }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 10) {
            HStack {
                Text(String(localized: "settings.roi.title", table: "Inbox"))
                    .font(AkortTypography.sectionTitle)
                    .foregroundStyle(AkortColor.ink)
                Spacer()
                if let targetMissionId = store.selectedMissionId ?? store.missions.first?.id {
                    Button {
                        Task { await store.refreshMissionRoi(missionId: targetMissionId) }
                    } label: {
                        Image(systemName: "arrow.clockwise")
                            .foregroundStyle(AkortColor.muted)
                            .frame(minWidth: AkortMetrics.minHitTarget, minHeight: AkortMetrics.minHitTarget)
                    }
                    .accessibilityLabel(String(localized: "settings.roi.refresh", table: "Inbox"))
                    .accessibilityIdentifier("settings.roi.refresh")
                }
            }

            if let efficiency = store.delegationEfficiency {
                VStack(alignment: .leading, spacing: 10) {
                    HStack {
                        Text(String(localized: "settings.roi.efficiency_title", table: "Inbox"))
                            .font(AkortTypography.sectionTitle)
                            .foregroundStyle(AkortColor.ink)
                        Spacer()
                        Text(
                            InboxFormat.render(
                                String(localized: "settings.roi.token_savings_badge", table: "Inbox"),
                                ["pct": "\(efficiency.inputTokenSavingsPct)%"]
                            )
                        )
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.stateRunning)
                    }

                    HStack(spacing: 10) {
                        metricTile(
                            label: String(localized: "settings.roi.observed_spend", table: "Inbox"),
                            value: efficiency.hasCostData
                                ? InboxFormat.formatMicros(efficiency.actualCostMicros)
                                : String(localized: "settings.roi.cost_unavailable", table: "Inbox")
                        )
                        metricTile(
                            label: String(localized: "settings.roi.single_thread_est", table: "Inbox"),
                            value: efficiency.hasCostData
                                ? InboxFormat.formatMicros(efficiency.estimatedSingleThreadCostMicros)
                                : InboxFormat.formatTokenCount(efficiency.estimatedSingleThreadTokens)
                        )
                    }

                    HStack(spacing: 10) {
                        metricTile(
                            label: String(localized: "settings.roi.tokens_total", table: "Inbox"),
                            value: InboxFormat.formatTokenCount(efficiency.actualTotalTokens)
                        )
                        metricTile(
                            label: String(localized: "settings.roi.tokens_cached", table: "Inbox"),
                            value: InboxFormat.formatTokenCount(efficiency.actualCachedTokens)
                        )
                    }

                    Text(
                        InboxFormat.render(
                            String(localized: "settings.roi.lanes_summary", table: "Inbox"),
                            [
                                "plannedPct": "\(efficiency.plannedFirstPassPct)%",
                                "plannedRounds": InboxFormat.formatTenths(efficiency.plannedAvgRoundsTenths),
                                "specCatches": "\(efficiency.precodeSpecCatches)",
                                "deltaSaves": "\(efficiency.deltaReviewSaves)"
                            ]
                        )
                    )
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.body)

                    if !efficiency.allSamplesPriced || !efficiency.usagePagesComplete {
                        Text(
                            InboxFormat.render(
                                String(localized: "settings.roi.partial_coverage", table: "Inbox"),
                                [
                                    "priced": "\(efficiency.pricedSampleCount)",
                                    "total": "\(efficiency.totalSampleCount)"
                                ]
                            )
                        )
                        .font(AkortTypography.badge)
                        .foregroundStyle(AkortColor.reconnect)
                    }
                }
                .padding(14)
                .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                .overlay(
                    RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                        .stroke(AkortColor.cardEdge, lineWidth: 1)
                )
                .accessibilityIdentifier("settings.roi.efficiency_card")
            }

            if orderedSummaries.isEmpty && store.delegationEfficiency == nil {
                Text(String(localized: "settings.roi.empty", table: "Inbox"))
                    .font(AkortTypography.metadata)
                    .foregroundStyle(AkortColor.muted)
                    .padding(14)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
            } else {
                ForEach(orderedSummaries, id: \.missionId) { summary in
                    VStack(alignment: .leading, spacing: 8) {
                        HStack {
                            Text(summary.missionId)
                                .font(AkortTypography.sectionTitle)
                                .foregroundStyle(AkortColor.ink)
                            Spacer()
                            Text(
                                InboxFormat.render(
                                    String(localized: "settings.roi.routing_savings", table: "Inbox"),
                                    ["amount": InboxFormat.formatSignedMicros(summary.routingSavingsMicros)]
                                )
                            )
                            .font(AkortTypography.badge)
                            .foregroundStyle(summary.routingSavingsMicros >= 0 ? AkortColor.stateRunning : AkortColor.reconnect)
                        }

                        HStack(spacing: 10) {
                            metricTile(
                                label: String(localized: "settings.roi.mission_observed", table: "Inbox"),
                                value: InboxFormat.formatMicros(summary.observedCostMicros)
                            )
                            metricTile(
                                label: String(localized: "settings.roi.coordinator_cost", table: "Inbox"),
                                value: InboxFormat.formatMicros(summary.coordinatorCostMicros)
                            )
                        }

                        Text(
                            InboxFormat.render(
                                String(localized: "settings.roi.counterfactual_band", table: "Inbox"),
                                [
                                    "low": InboxFormat.formatSignedMicros(summary.contextCounterfactualLowMicros),
                                    "mid": InboxFormat.formatSignedMicros(summary.contextCounterfactualMidMicros),
                                    "high": InboxFormat.formatSignedMicros(summary.contextCounterfactualHighMicros)
                                ]
                            )
                        )
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.muted)

                        Text(
                            InboxFormat.render(
                                String(localized: "settings.roi.compactions_spec", table: "Inbox"),
                                [
                                    "avoided": "\(summary.compactionsAvoided200k)",
                                    "observed": "\(summary.compactionsObserved)",
                                    "catches": "\(summary.specCatches)",
                                    "conflicts": "\(summary.fileLockConflictsPrevented)"
                                ]
                            )
                        )
                        .font(AkortTypography.metadata)
                        .foregroundStyle(AkortColor.body)

                        if let deltaPct = summary.pairedDeltaReviewSavingsPct {
                            Text(
                                InboxFormat.render(
                                    String(localized: "settings.roi.delta_review_pct", table: "Inbox"),
                                    ["pct": InboxFormat.formatPercentDouble(deltaPct)]
                                )
                            )
                            .font(AkortTypography.badge)
                            .foregroundStyle(AkortColor.accent)
                        }
                    }
                    .padding(14)
                    .background(AkortColor.panel, in: RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous))
                    .overlay(
                        RoundedRectangle(cornerRadius: AkortMetrics.groupedPanelRadius, style: .continuous)
                            .stroke(AkortColor.cardEdge, lineWidth: 1)
                    )
                    .accessibilityIdentifier("settings.roi.mission.\(summary.missionId)")
                }
            }
        }
        .accessibilityIdentifier("settings.roi.section")
    }

    private func metricTile(label: String, value: String) -> some View {
        VStack(alignment: .leading, spacing: 2) {
            Text(label)
                .font(AkortTypography.badge)
                .foregroundStyle(AkortColor.muted)
            Text(value)
                .font(AkortTypography.sectionTitle)
                .foregroundStyle(AkortColor.ink)
        }
        .padding(10)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(AkortColor.raised, in: RoundedRectangle(cornerRadius: 10, style: .continuous))
    }
}
